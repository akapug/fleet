//! EFFECTS ARE OTHER DUTIES' (`Seams`): the pane host's account door and panes, the seat register, relaunch and wall
//! lifecycle (duty 2), chat and pages (duty 9), the harness keys and precompute (duties 2 and 5). The front binds them; an
//! arm nothing binds says so in the pass's lines and acts on nothing. Files this duty owns are written here: the state
//! file, the alias and its target history. No token is printed, logged or stored.

mod account_question;
pub mod agy;
mod chain_life;
pub mod drain;
pub mod helpers;
mod login_end;
mod near_wall;
pub mod evidence;
pub mod pace;
pub mod rehearse;
pub mod rule;

use crate::orcaread;
use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use rule::{Held, Reading, Row, Rule, MEASURED, OBSERVED, PENDING, UNMEASURED};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The live pass's worker thread (`serve`): the verb answers within `autoswitch.answer_s` while the pass runs on.
pub const PASS_THREAD: &str = "autoswitch-pass";

pub const USAGE: &str = "usage: fleet autoswitch [--dry-run] [--threshold F] [--assume-pct P]
  One pass: gauge the account the fleet home burns, and at its weekly or 5-hour wall switch the pane host to
  the account with the soonest weekly reset that has room, retarget the fleet home onto it and verify.
  --dry-run switches nothing and writes nothing; --assume-pct (dry run only) rehearses a reading.";
pub const NOT_BOUND: &str = "not bound on this front";
/// What a front that binds no seat doors at all answers: the pass would read no seat and move none.
pub const UNBOUND_FRONT: &str = "duty 2's seat doors are not bound to this front (board::Sources.autoswitch), so a pass could read no seat and move none";

pub use fleetd_seats::host::ratelimits::MeterReading;

/// One account the pane host manages.
#[derive(Clone, Debug, Default)]
pub struct HostAccount {
    pub id: String,
    pub email: String,
    pub home: String,
    /// What the pane host's own rate-limit snapshot says for this managed id.
    pub reading: MeterReading,
    /// True when the pane host lists this managed id as `claude.activeAccountId`.
    pub active: bool,
}

/// One live harness process from duty 2's census.
#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub seat: Option<String>,
    pub session: Option<String>,
    pub home: Option<String>,
    /// An Anthropic (Claude) harness.
    pub claude: bool,
    pub child: bool,
    pub headless: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Proof {
    pub ok: Option<bool>,
    pub why: String,
    pub served: Vec<String>,
}

/// What a relaunch asks of the seat domain.
#[derive(Clone, Debug, Default)]
pub struct Relaunch {
    pub why: String,
    pub first_turn: Option<String>,
    pub no_drain: bool,
    /// The Claude move at the seat's turn end (`fleet seat relaunch <seat>`, queued: its exit typed now, held by Claude Code
    /// to the turn end, the seat waker starts it again) rather than `--now`: a seat that is not walled is never cut mid-turn.
    /// With `no_drain` nothing is queued: the seat is stopped now only if its turn still reads ended at the stop, else the
    /// answer is an `Err` that says [`TURN_STARTED`].
    pub turn_end: bool,
    /// The conversation it must resume. The login it starts on is the record's recipe and the host's selection, both
    /// settled before the ask.
    pub session: Option<String>,
}

/// A relaunch's answer: ok only once the new process is proved started; queued when the old pane was stopped.
#[derive(Clone, Debug, Default)]
pub struct Started {
    pub ok: bool,
    pub queued: bool,
    pub detail: String,
    /// After a refusal past the stop: Some(true) when the census read the old process gone, None when it could not say.
    pub old_gone: Option<bool>,
}

/// Live identity from the pane owner, never reconstructed from the seat register or screen text.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DialogBinding {
    pub pane: String,
    /// Changes when the conversation occupying the pane changes, even if the session name is reused.
    pub generation: String,
    pub session: String,
}

impl DialogBinding {
    fn known(&self) -> bool {
        [&self.pane, &self.generation, &self.session].iter().all(|s| !s.trim().is_empty())
    }
}

pub struct DialogPane {
    pub screen: String,
    pub binding: Option<DialogBinding>,
    /// Why `binding` is None, as the pane's owner read said it.
    pub why: Option<String>,
}

/// `seats.blocking_prompts` as this pass holds it, for the seats' own reader; unset, the reader takes the shipped rows.
struct CliQuestions(Value);

impl fleetd_seats::host::Settings for CliQuestions {
    fn get(&self, key: &str) -> Result<Value, String> {
        if key == fleetd_seats::cliprompt::KEY && self.0.is_array() { Ok(self.0.clone()) } else { Err(format!("{key} is not set")) }
    }
}

impl DialogPane {
    /// The one say of a pane whose owner is not proven, with the reason.
    fn unproven(&self) -> String {
        format!("its pane or conversation generation is UNKNOWN ({})", self.why.as_deref().unwrap_or("no reason given"))
    }
}

/// A dialog write the host was asked for: `confirmed` when it answered sent, else UNKNOWN (`why`); `window` is the
/// measured read-to-write window the pass logs with every real send (owner read, screen read, send return).
#[derive(Clone, Debug, Default)]
pub struct DialogSent {
    pub confirmed: bool,
    pub window: String,
    pub why: Option<String>,
}

/// One key of the account question's answer (`account_question`): the cursor one row up or down, or Enter on the row it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKey {
    Up,
    Down,
    Enter,
}

/// What proves a line owed where no limit dialog stood: the seat's transcript ends on the refusal.
const NO_DIALOG: &str = "stopped at a limit refusal with no dialog";

/// The words a front's refusal carries for a dialog write already spent on this pane and conversation generation
/// (fleetd-seats' fence claim): it is never asked again, and the seat is told by hand.
pub const DIALOG_SPENT: &str = fleetd_seats::duty::FENCE_SPENT;

/// The words a front's refusal carries when a seat to be stopped only between turns no longer read so at its stop
/// (fleetd-seats' stop): nothing was stopped, and a later pass may ask again.
pub const TURN_STARTED: &str = fleetd_seats::relaunchstop::TURN_STARTED;

/// The words a front's refusal carries when a person is attending the pane (fleetd-seats' presence gate): nothing was
/// typed or claimed, the lead is told once, and a later pass may answer the dialog.
pub const DIALOG_PRESENT: &str = fleetd_seats::duty::FENCE_PRESENT;

/// Every seat the last pass left STUCK on a limit dialog, read from the state file the pass writes: `{seat: {kind, why,
/// at, debt}}`, where kind is `unconfirmed`, `reread-failed` or `second-dialog` and debt the owed pane binding. A
/// state file that is absent reads empty; one that does not read is `Err` (UNKNOWN, never no debt). Duty 2's seat-health
/// Tick shows each as its own row (`fleet q seat-health`), gone once the pass settles the debt.
pub fn dialog_debt(root: &Path) -> Result<BTreeMap<String, Value>, String> {
    let Some(doc) = read_doc(root)? else { return Ok(BTreeMap::new()) };
    let stuck = doc.get("dialog_stuck").and_then(Value::as_object).cloned().unwrap_or_default();
    Ok(stuck.into_iter().map(|(seat, row)| {
        let debt = doc["dialog_pending"].get(&seat).cloned().unwrap_or(Value::Null);
        let mut row = row;
        row["debt"] = debt;
        (seat, row)
    }).collect())
}

/// The state file the pass writes, None when it is absent; Err when it does not read.
fn read_doc(root: &Path) -> Result<Option<Value>, String> {
    read_doc_with(root, &Settings::load(root)?)
}

pub(crate) fn state_path(root: &Path, s: &Settings) -> PathBuf {
    state_dir(root).join(s.text("autoswitch.state_file"))
}

pub(crate) fn read_doc_with(root: &Path, s: &Settings) -> Result<Option<Value>, String> {
    let path = state_path(root, s);
    let max = s.number("autoswitch.state_max_bytes").unwrap_or_default().max(0.0) as u64;
    let bytes = match fleetd_infra::filecache::read_bounded(&path, max) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return Err(format!("{} is past autoswitch.state_max_bytes", path.display()));
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    fleetd_infra::json::decode::<Value>(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

/// The child-lane cuts the switch passes made and that still stand at `now`: `{seat: (lanes, until, what)}`: the main-seat
/// pace's (crate::modes::Verdict::Trim, written by the agy and codex passes under `pace::TRIM_KEY`, what `pace cut`) and, while
/// `autoswitch.prewall_drain_refuse` is on, the pre-wall drains (`drain::KEY`, 0 lanes, what `pre-wall drain`), the lower
/// standing; and a pace rest that stands (`pace::REST_KEY`, 0 lanes: the seat answers asks only), read against the seat's own rest
/// record, so a rest a hand ended early cuts nothing. Every door and width reader bounds the seat by it, its own word included (crate::capacity::Inputs::pace_cuts).
/// An absent state file reads none; one that does not read is Err.
pub fn lane_cuts_with(root: &Path, s: &Settings, now: f64) -> Result<BTreeMap<String, (u64, f64, &'static str)>, String> {
    let Some(doc) = read_doc_with(root, s)? else { return Ok(BTreeMap::new()) };
    let rows = |key: &str| doc.get(key).and_then(Value::as_object).into_iter().flatten()
        .filter_map(|(seat, row)| Some((seat.clone(), row["lanes"].as_u64(), row["until"].as_f64().filter(|u| *u > now)?)))
        .collect::<Vec<_>>();
    let mut cuts: BTreeMap<String, (u64, f64, &'static str)> = rows(pace::TRIM_KEY).into_iter()
        .filter(|(seat, ..)| crate::modes::main_burst(seat, s, now).is_none()) // the owner's word ends it now, not at the next pass
        .filter_map(|(seat, lanes, until)| Some((seat, (lanes?, until, "pace cut")))).collect();
    if s.flag(drain::REFUSE_KEY) {
        for (seat, _, until) in rows(drain::KEY) {
            cuts.insert(seat, (0, until, "pre-wall drain"));
        }
    }
    let rest_rows = rows(pace::REST_KEY);
    if !rest_rows.is_empty() {
        let rest_dir = fleetd_seats::lifecycle::rest_dir_at(root, s.get(fleetd_seats::lifecycle::REST_DIR_KEY).as_str());
        for (seat, _, until) in rest_rows {
            if fleetd_seats::lifecycle::RestReading::from(fleetd_seats::wake::read::rest_record_in(&rest_dir, &seat))
                .standing(now)
                .is_some_and(|r| r.until == Some(until))
            {
                cuts.insert(seat, (0, until, "pace rest, answers only"));
            }
        }
    }
    Ok(cuts)
}

/// The words a host's refusal carries for a pane handle it has dropped: no later read of that handle can answer.
const PANE_GONE: &str = "terminal_handle_stale";

/// An ask that waits for a seat's answer, as chat's own record names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAsk {
    pub id: String,
    pub room: String,
    pub from: String,
    /// The seat has read it.
    pub seen: bool,
}

/// Other duties' effects, bound by the front. Every arm defaults to NOT_BOUND, never to a pretended success.
pub trait Seams: Send + Sync {
    fn host_accounts(&self) -> Result<Vec<HostAccount>, String> { Err(NOT_BOUND.into()) }
    fn host_exposure(&self) -> Result<Option<String>, String> { Ok(None) }
    fn host_select(&self, _id: &str) -> Result<(), String> { Err(NOT_BOUND.into()) }
    fn census(&self) -> Result<Vec<Proc>, String> { Err(NOT_BOUND.into()) }
    /// One census walk with its completeness: `(rows, incomplete_reason)`. A partial walk is still good evidence for
    /// the processes it observed (refusal reads, live dialogs), while `incomplete_reason.is_some()` means absence from
    /// `rows` cannot prove a seat is not running.
    fn census_with_gap(&self) -> Result<(Vec<Proc>, Option<String>), String> {
        self.census().map(|procs| (procs, None))
    }
    /// Open a pass-scoped fresh census window on the current thread (no-op for seams without a census cache).
    fn begin_pass(&self) {}
    /// Invalidate any pass-scoped census held on the current thread (called on seam mutations and after slow proofs).
    fn invalidate_pass(&self) {}
    /// Close the pass-scoped census window on the current thread when the pass ends.
    fn end_pass(&self) {}
    fn records(&self) -> Result<Vec<(String, Value)>, String> { Err(NOT_BOUND.into()) }
    /// Write `now` under the seat's custody fence when its record still reads `was` (compare-and-swap).
    fn put_record(&self, _seat: &str, _was: &Value, _now: &Value) -> Result<(), String> { Err(NOT_BOUND.into()) }
    /// `Err` is a refusal before stop; a failure after stop must return `Started` with `queued` set.
    fn relaunch(&self, _seat: &str, _ask: &Relaunch) -> Result<Started, String> { Err(NOT_BOUND.into()) }
    fn lift(&self, _seat: &str, _episode: &str, _why: &str) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// Rest the seat until `until`; `answers`: it still answers the asks put to it (a rest for pace), so its watch stays armed.
    fn park(&self, _seat: &str, _until: f64, _why: &str, _answers: bool) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// End the seat's standing rest (the agy pace pass ends only a rest it wrote).
    fn unrest(&self, _seat: &str, _why: &str) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// The asks another seat or the owner put to this one that wait for its answer, as chat's own record reads them.
    fn open_asks(&self, _seat: &str) -> Result<Vec<OpenAsk>, String> { Err(NOT_BOUND.into()) }
    /// Type `line` into the seat's pane through the pace rest that began at `rest_at`, and through no other hold. `Err` must mean
    /// nothing was typed.
    fn put_ask(&self, _seat: &str, _rest_at: f64, _line: &str) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// The seat's first named lead in the paging order (room project, outbox project, integrator).
    fn lead(&self, _seat: &str) -> Result<Option<String>, String> { Err(NOT_BOUND.into()) }
    /// The last screen and the identity that owns it, from one observation. `None` binding means unproved identity;
    /// `Ok(None)` means no live pane, which is not proof that a debt's original dialog cleared.
    /// The front does not bind this today. A future binding must supply live proof, not record or census fallbacks.
    fn pane(&self, _seat: &str) -> Result<Option<DialogPane>, String> { Err(NOT_BOUND.into()) }
    /// Optional read-only screen peek (no census walk / owner fence) used by quiet-seat looks to skip fenced `pane()` when
    /// the screen shows no question, prompt, unknown page, or dialog. `None` means unbound (fall back to `pane()`).
    fn pane_screen(&self, _seat: &str) -> Option<Result<Option<String>, String>> { None }
    /// One Enter only while `binding` still owns the pane, the seat is not held and the screen read last still passes
    /// `expect` (option 1 selected). Check and press under pane custody; `Err` must mean no Enter was sent. `Ok` with
    /// `confirmed` false is an Enter the host may have typed: spent, never pressed again.
    /// `refusal` is the limit refusal it answers ([`Pass::walled_at`]), claimed once each; empty, the conversation generation's one.
    fn enter(&self, _seat: &str, _binding: &DialogBinding, _refusal: &str, _expect: &dyn Fn(&str) -> bool) -> Result<DialogSent, String> { Err(NOT_BOUND.into()) }
    /// One line through the empty-composer typer only while the screen still passes `expect` (the dialog gone), under the
    /// same identity and hold fence as `enter`. `Err` must mean no line was sent.
    fn type_line(&self, _seat: &str, _binding: &DialogBinding, _refusal: &str, _line: &str, _expect: &dyn Fn(&str) -> bool) -> Result<DialogSent, String> { Err(NOT_BOUND.into()) }
    /// One key at Claude Code's account question, under the same identity, presence, hold and claim fence as `enter`:
    /// pressed only while the screen read last still passes `expect` (this very page with its cursor on the row the key was
    /// chosen for). `step` names the press, so each is claimed once per conversation generation. `Err` must mean no key
    /// went. A front binds all three keys or none: an Enter without the arrows would strand the pane on the second page.
    fn account_key(&self, _seat: &str, _binding: &DialogBinding, _key: DialogKey, _step: &str, _expect: &dyn Fn(&str) -> bool) -> Result<DialogSent, String> { Err(NOT_BOUND.into()) }
    /// `/rename` and the seat's own title, typed into its pane under `type_line`'s fence, only while the seat's turn reads
    /// ended. `Ok(None)`: `seats.session_rename` is off or the seat has no title to give. `Err` must mean nothing was typed.
    fn rename(&self, _seat: &str, _binding: &DialogBinding, _expect: &dyn Fn(&str) -> bool) -> Result<Option<DialogSent>, String> { Err(NOT_BOUND.into()) }
    /// Why the seat is held from typing, or None.
    fn held(&self, _seat: &str) -> Result<Option<String>, String> { Err(NOT_BOUND.into()) }
    /// The quota banner on the seat's own pane, or None (agy's wall).
    fn pane_wall(&self, _seat: &str) -> Result<Option<String>, String> { Err(NOT_BOUND.into()) }
    /// Why the seat's own process still runs work — duty 2's verdict, the word `fleet seat state` shows: its turn mid,
    /// or a live tool process of its own past its turn end (its helpers, a fab job; fleetd_seats::working). `None` is a
    /// seat read between turns, and an `Err` is UNKNOWN: neither is evidence of work. The agy pass asks it before it
    /// treats a wall park or banner as in force, so a seat waiting on its helpers is never read as quiet.
    fn working(&self, _seat: &str) -> Result<Option<String>, String> { Err(NOT_BOUND.into()) }
    /// The state word `fleet seat state` shows for a seat whose own process that same reader proves gone (Asleep, ...).
    /// `None` is a seat not proven gone; an `Err` is UNKNOWN.
    fn stopped(&self, _seat: &str) -> Result<Option<String>, String> { Err(NOT_BOUND.into()) }
    /// One chat row as the autoswitch machine label, in `room` or as a DM to `dm`, once per `key`.
    fn say(&self, _room: &str, _text: &str, _dm: Option<&str>, _key: Option<&str>) -> Result<(), String> { Err(NOT_BOUND.into()) }
    fn page_owner(&self, _title: &str, _body: &str) -> Result<String, String> { Err(NOT_BOUND.into()) }
    fn prove(&self, _home: &str, _model: &str) -> Proof { Proof { ok: None, why: format!("the proof is {NOT_BOUND}"), served: vec![] } }
    /// Fleet's harness keys rendered onto the target home before the alias moves (duty 2 seatconfig).
    fn prepare_home(&self, _home: &str) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// The precompute guard pass after the alias moved (duty 5).
    fn after_switch(&self) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// A vendor CLI's own reading (agy usage --json), its stdout; an env value that is empty unsets that key.
    fn exec(&self, _argv: &[String], _env: &[(String, String)], _cwd: &Path, _timeout_s: f64) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// Orca account CLI (`orca account list`/`select --agent antigravity --json`) when the front binds Orca auto-discovery.
    fn orca_exec(&self, _argv: &[String], _timeout_s: f64) -> Result<String, String> { Err(NOT_BOUND.into()) }
    /// A single live agy process's (store root, conversation); `Ok(None)` only on proved absence.
    /// Unreadable or ambiguous census (including multiple candidates) is `Err`, never absence. Unbound on the front.
    fn agy_live(&self, _seat: &str, _record: &Value) -> Result<Option<(String, String)>, String> { Err(NOT_BOUND.into()) }
}

pub type Bound = Arc<dyn Seams>;

/// A test's front with no doors bound: every effect answers NOT_BOUND (the trait's own defaults).
#[cfg(test)]
pub(crate) struct NoDoors;
#[cfg(test)]
impl Seams for NoDoors {}

static LIVE_PASSES: OnceLock<Mutex<BTreeMap<PathBuf, Vec<std::thread::JoinHandle<()>>>>> = OnceLock::new();

fn pass_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn hold_pass(root: &Path, pass: std::thread::JoinHandle<()>) {
    let mut map = LIVE_PASSES.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.retain(|_, held| {
        held.retain(|p| !p.is_finished());
        !held.is_empty()
    });
    map.entry(pass_key(root)).or_default().push(pass);
}

/// Whether a live pass started under `root` still runs.
fn pass_runs(root: &Path) -> bool {
    LIVE_PASSES.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&pass_key(root)).is_some_and(|held| held.iter().any(|p| !p.is_finished()))
}

/// Wait up to `bound` for every live autoswitch pass started under `root` to finish and save state.
pub(crate) fn join_passes(root: &Path, bound: Duration) -> usize {
    let held = {
        let mut map = LIVE_PASSES.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&pass_key(root)).unwrap_or_default()
    };
    let until = Instant::now() + bound;
    let mut running = 0;
    for pass in held {
        while !pass.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if pass.is_finished() {
            let _ = pass.join();
        } else {
            running += 1;
        }
    }
    running
}

/// Whether `caller` may move a running seat: the off-home move relaunches a seat as duty 2's kernel act, so it is held to
/// its own explicit grant, `autoswitch.run` (fleetd_seats::identity::AUTOSWITCH_RUN), which only the estate administrator
/// gives, to the timer's unit key or a seat. Never a name (a label carries no provenance), and never `seats.manage`, which
/// the unit policy forbids a unit (`units.grants`). The rest of a live pass (the gauge, the host switch, the agy pass) runs
/// for any caller, as it did before this gate: a caller without the grant is told, in the pass's lines, which move waited.
pub fn may_move_seats(caller: &crate::Caller) -> bool {
    caller.capabilities.iter().any(|c| c == fleetd_seats::identity::AUTOSWITCH_RUN)
}

fn safe_secs(secs: f64, cap: f64, fallback: f64) -> Duration {
    let clamped = if secs.is_finite() { secs.clamp(0.0, cap) } else { fallback };
    fleetd_infra::time::safe_duration_secs(clamped)
}

/// The verb on the front's seam: dry runs answer synchronously; live passes run on `PASS_THREAD` within `autoswitch.answer_s`,
/// moving seats only for a caller that [`may_move_seats`].
pub fn serve(call: &Verb, args: &[String]) -> CliAnswer {
    // The live front always binds duty 2's doors (fleetd-front `AutoswitchSeams`); a front that binds none has no switch.
    let Some(seams) = call.sources.autoswitch.clone() else {
        return CliAnswer::refuse(1, format!("fleet autoswitch: {UNBOUND_FRONT}; nothing ran"));
    };
    let threshold = match parse_args(args) {
        Ok((true, _, _)) | Err(_) => return run(call.state_root, args, call.now, seams.as_ref()),
        Ok((false, t, _)) => t,
    };
    let moves = may_move_seats(&call.caller);
    let s = match Settings::load(call.state_root) { Ok(s) => s, Err(why) => return CliAnswer::refuse(1, format!("fleet autoswitch: UNKNOWN: {why}")) };
    let (budget, state_dir) = (answer_budget(&s, call.deadline), call.state_root.join(".state"));
    let state_path = state_dir.join(s.text("autoswitch.state_file"));
    let log_path = log_path(call.state_root, &s);
    let (root, now, (tx, rx)) = (call.state_root.to_path_buf(), call.now, mpsc::sync_channel::<Result<CliAnswer, String>>(1));
    let spawned = std::thread::Builder::new().name(PASS_THREAD.into()).spawn(move || {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold(PASS_THREAD, || run_loaded(&root, s, seams.as_ref(), now, false, threshold, None, moves, "pass")))) {
            Ok(ans) => { let _ = tx.send(Ok(ans)); }
            Err(payload) => { let (kind, words) = panic_words(payload.as_ref()); drop(payload); append_incident_log(&log_path, now, &kind); let _ = tx.send(Err(words)); }
        }
    });
    match spawned {
        Ok(pass) => hold_pass(call.state_root, pass),
        Err(e) => return CliAnswer::refuse(1, format!("fleet autoswitch: the pass failed: worker thread did not start: {e}")),
    }
    let budget = safe_secs(budget, 3600.0, 25.0);
    match rx.recv_timeout(budget) {
        Ok(Ok(ans)) => ans,
        Ok(Err(words)) => CliAnswer::refuse(1, format!("fleet autoswitch: the pass failed: {words}")),
        Err(mpsc::RecvTimeoutError::Timeout) => CliAnswer::out(0, vec![format!("fleet autoswitch: the pass is still running after {}s (autoswitch.answer_s, under fleetd's handler bound); it holds the pass lock to its end, so the next pass skips until it is done, and what it decides lands in {}", rule::g(budget.as_secs_f64()), state_path.display())]),
        Err(mpsc::RecvTimeoutError::Disconnected) => CliAnswer::refuse(1, "fleet autoswitch: the pass failed: worker exited without an answer".into()),
    }
}

fn answer_budget(s: &Settings, deadline: Option<std::time::Instant>) -> f64 {
    let budget = s.number("autoswitch.answer_s").unwrap_or(20.0);
    let Some(expires) = deadline else { return budget };
    let whole = s
        .get("fleetd.handler_deadlines_s")
        .get(fleetd_infra::duty::WORDS_OP)
        .and_then(Value::as_f64)
        .or_else(|| s.number("fleetd.handler_timeout_s"))
        .unwrap_or(30.0);
    let left = expires.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
    budget.min(left - (whole - budget).max(0.0)).max(0.0)
}

fn panic_words(payload: &(dyn std::any::Any + Send)) -> (String, String) {
    let raw = payload.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "non-string panic".into());
    if let Some((h, _)) = raw.split_once(": ") { if !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return (h.to_owned(), raw); } }
    ("Panic".to_owned(), format!("Panic: {raw}"))
}

fn log_path(root: &Path, s: &Settings) -> PathBuf {
    let name = s.text("autoswitch.log_file");
    root.join(".state").join(if name.is_empty() { "autoswitch.log".to_owned() } else { name })
}

/// The size past which the log is moved aside to `<log>.1` (one generation kept) before the next line: a line a pass
/// every 300 s keeps the file in the low megabytes, never growing without end.
const LOG_ROTATE_BYTES: u64 = 8 << 20;

// writes: fleet's own
fn append_log_line(log_path: &Path, now: f64, msg: &str) {
    if let Some(dir) = log_path.parent() { let _ = fleetd_infra::fs::create_private_dirs(dir); }
    if std::fs::symlink_metadata(log_path).is_ok_and(|m| m.is_file() && m.len() > LOG_ROTATE_BYTES) {
        let mut aside = log_path.as_os_str().to_owned();
        aside.push(".1");
        let _ = std::fs::rename(log_path, PathBuf::from(aside));
    }
    let line = format!("{} {msg}\n", crate::clock::utc_stamp(now));
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    if let Ok(mut fh) = fleetd_infra::fs::open_no_follow(log_path, &mut opts, false) { let _ = fh.write_all(line.as_bytes()); }
}

fn append_incident_log(log_path: &Path, now: f64, kind: &str) {
    append_log_line(log_path, now, &format!("fleet autoswitch: pass raised {kind}; outcome UNKNOWN"));
}

#[derive(Default)]
struct KickState {
    pending: bool,
    stopped: bool,
    /// Counts the kicks taken: a newer kick ends the older one's question follow.
    kicks: u64,
    worker: Option<std::thread::JoinHandle<()>>,
    /// The looks between two passes (`watch_wall`), and when they end unless a pass asks for more.
    watch: Option<std::thread::JoinHandle<()>>,
    watch_until: Option<Instant>,
    /// The looks after a timer's pass that moved the fleet home (`follow_pass`).
    follow: Option<std::thread::JoinHandle<()>>,
}

/// How long a timer's pass is followed: the looks end before the next pass, one `autoswitch.every` (300 s) after it began.
pub const FOLLOW_PASS: Duration = Duration::from_secs(240);

/// Coalesced refusal-kick controller: one pending pass at a time, waits `autoswitch.kick_settle_s`, runs a live
/// autoswitch pass, appends its summary line to `autoswitch.log_file`, and exits cleanly on `stop()`.
#[derive(Default)]
pub struct Kicker {
    state: Mutex<KickState>,
    wake: Condvar,
}

struct PendingGuard(Arc<Kicker>);
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).pending = false;
    }
}

struct JoinOnDrop(Option<std::thread::JoinHandle<()>>);
impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

impl Kicker {
    pub fn new() -> Self { Self::default() }

    pub fn stop(&self) {
        let held = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            self.wake.notify_all();
            [st.worker.take(), st.watch.take(), st.follow.take()]
        };
        for h in held.into_iter().flatten() { let _ = h.join(); }
    }

    /// Whether the looks a timer's pass started (`follow_pass`) are still under way. THE END OF A FOLLOW IS AN EVENT, and
    /// a test that waits for it waits for this, never for the silence after the looks: a wait on silence pays its whole
    /// limit every run (`rust/testsupport/wait.rs`).
    pub fn follow_running(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).follow.as_ref().is_some_and(|h| !h.is_finished())
    }

    /// Observe a served hook event: kick one autoswitch pass on a weekly-limit refusal from `StopFailure`
    /// (`error == "rate_limit"`) or a failed subagent task notification in `UserPromptSubmit`.
    pub fn on_hook_event(self: &Arc<Self>, root: &Path, seams: Bound, event: &str, payload: &Map<String, Value>) -> bool {
        let text = match event {
            "StopFailure" => {
                if payload.get("error").and_then(Value::as_str) != Some("rate_limit") { return false; }
                payload.get("last_assistant_message").and_then(Value::as_str).filter(|s| !s.is_empty())
                    .or_else(|| payload.get("error_details").and_then(Value::as_str)).unwrap_or("")
            }
            "UserPromptSubmit" => {
                let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
                if !prompt.contains("<task-notification>") || !prompt.contains("rate_limit") { return false; }
                prompt
            }
            _ => return false,
        };
        self.kick_on_refusal(root, seams, text, "rate_limit")
    }

    pub fn kick_on_refusal(self: &Arc<Self>, root: &Path, seams: Bound, text: &str, error: &str) -> bool {
        let Ok(s) = Settings::load(root) else { return false };
        if !rule::is_refusal(&s.words("autoswitch.refusal_words"), text, Some(error), None) { return false; }
        let Some(wait) = s.number("autoswitch.kick_settle_s").filter(|w| w.is_finite() && *w >= 0.0) else { return false };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped || st.pending { return false; }
        st.pending = true;
        st.kicks += 1;
        let mine = st.kicks;
        self.wake.notify_all();
        let prev_slot = Arc::new(Mutex::new(st.worker.take()));
        let prev_in = Arc::clone(&prev_slot);
        let (this, root) = (Arc::clone(self), root.to_path_buf());
        let spawned = std::thread::Builder::new().name("autoswitch-kick".into()).spawn(move || {
            let guard = PendingGuard(Arc::clone(&this));
            let prev = JoinOnDrop(prev_in.lock().unwrap_or_else(|e| e.into_inner()).take());
            if wait > 0.0 {
                let st = this.state.lock().unwrap_or_else(|e| e.into_inner());
                let (st, _) = this.wake.wait_timeout_while(st, safe_secs(wait, 3600.0, 0.0), |x| !x.stopped)
                    .unwrap_or_else(|e| e.into_inner());
                if st.stopped { return; }
            } else if this.state.lock().unwrap_or_else(|e| e.into_inner()).stopped {
                return;
            }
            // Wait for any predecessor's active look on this worker thread (never on the hook caller's thread)
            // before starting the new pass, and re-check stopped so shutdown never runs an extra pass.
            drop(prev);
            if this.state.lock().unwrap_or_else(|e| e.into_inner()).stopped {
                return;
            }
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            let lp = log_path(&root, &s);
            // A kick has no caller, so it moves no seat: the timer's next pass does (`may_move_seats`). Its one log line is
            // the pass's own (`run_loaded`), headed as the kick's.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("autoswitch-kick", || run_loaded(&root, s, seams.as_ref(), now, false, None, None, false, KICK_HEAD)))) {
                Ok(_) => {}
                Err(payload) => {
                    let (kind, _) = panic_words(payload.as_ref());
                    drop(payload);
                    append_log_line(&lp, now, &format!("kick: the pass a limit refusal started failed ({kind})"));
                }
            }
            // The next refusal may kick again while this one follows the move's questions.
            drop(guard);
            fleetd_infra::dutyio::fold("autoswitch-kick", || this.follow_questions(&root, seams.as_ref(), mine, None));
        });
        match spawned {
            Ok(h) => {
                st.worker = Some(h);
                true
            }
            Err(_) => {
                st.pending = false;
                st.worker = prev_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                false
            }
        }
    }
}

impl Kicker {
    pub fn watch_wall(self: &Arc<Self>, root: &Path, seams: Bound) {
        const WALL_LOOK_FOR_S: f64 = 600.0;
        let Ok(s) = Settings::load(root) else { return };
        let (every, span) = (s.number("autoswitch.wall_look_every_s").unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("autoswitch.wall_look_every_s")), WALL_LOOK_FOR_S);
        if !(every > 0.0 && span > 0.0) { return; }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped { return; }
        st.watch_until = Some(Instant::now() + safe_secs(span, 86_400.0, 0.0));
        if st.watch.as_ref().is_some_and(|h| !h.is_finished()) { return; }
        let (this, root) = (Arc::clone(self), root.to_path_buf());
        // A thread that does not start leaves the timer's passes, as before.
        st.watch = std::thread::Builder::new().name("autoswitch-wall-look".into()).spawn(move || this.wall_looks(&root, seams.as_ref(), every)).ok();
    }

    fn wall_looks(&self, root: &Path, seams: &dyn Seams, every: f64) {
        loop {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let (st, _) = self.wake.wait_timeout_while(st, safe_secs(every, 3600.0, 60.0), |x| !x.stopped).unwrap_or_else(|e| e.into_inner());
            if st.stopped || st.watch_until.is_none_or(|until| Instant::now() > until) { return; }
            let mine = st.kicks;
            drop(st);
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("autoswitch-wall-look", || wall_look(root, seams, now)))) {
                Ok(WallLook::Again) => {}
                Ok(WallLook::Away) => return,
                Ok(WallLook::Passed) => fleetd_infra::dutyio::fold("autoswitch-wall-look", || self.follow_questions(root, seams, mine, None)),
                Err(payload) => {
                    let (kind, _) = panic_words(payload.as_ref());
                    drop(payload);
                    if let Ok(s) = Settings::load(root) { append_log_line(&log_path(root, &s), now, &format!("look: the weekly wall look failed ({kind})")); }
                    return;
                }
            }
        }
    }

    /// A TIMER'S PASS THAT MOVED THE FLEET HOME IS FOLLOWED AS A KICK'S IS. Called as the pass's verb answers, which
    /// may be before the pass ends: that end is waited for here, on a thread of its own, and no caller waits. The looks
    /// ([`Kicker::follow_questions`]) hold the pass lock one at a time, end `span` from now at the latest, so the next
    /// pass finds it free, and end at once at `stop()`, but for a look under way. A pass that moved nothing starts
    /// none.
    pub fn follow_pass(self: &Arc<Self>, root: &Path, seams: Bound, span: Duration) {
        let end = Instant::now() + span;
        // A follow under way already looks. The reading under the lock stays: this one is not atomic with the spawn below.
        if self.follow_running() { return; }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped || st.follow.as_ref().is_some_and(|h| !h.is_finished()) || !(pass_runs(root) || moved_lately(root)) { return; }
        let (this, root) = (Arc::clone(self), root.to_path_buf());
        // A thread that does not start leaves the timer's passes, as before.
        st.follow = std::thread::Builder::new().name("autoswitch-follow".into()).spawn(move || {
            while pass_runs(&root) {
                let st = this.state.lock().unwrap_or_else(|e| e.into_inner());
                let (st, _) = this.wake.wait_timeout_while(st, Duration::from_secs(1), |x| !x.stopped).unwrap_or_else(|e| e.into_inner());
                if st.stopped || Instant::now() >= end { return; }
            }
            if !moved_lately(&root) { return; }
            // A newer kick ends these looks: it makes a pass and looks of its own.
            let mine = this.state.lock().unwrap_or_else(|e| e.into_inner()).kicks;
            fleetd_infra::dutyio::fold("autoswitch-follow", || this.follow_questions(&root, seams.as_ref(), mine, Some(end)));
        }).ok();
    }

    /// THE QUESTION COMES AFTER THE MOVE: Claude Code asks a seat which account its session goes on with at the seat's next message, a minute or two after the pass a limit refusal started moved the fleet home, and the timer's next pass is up to its period (300 s) away.
    fn follow_questions(&self, root: &Path, seams: &dyn Seams, mine: u64, end: Option<Instant>) {
        let Ok(s) = Settings::load(root) else { return };
        let (window, every) = (s.number("autoswitch.account_question_follow_s").unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("autoswitch.account_question_follow_s")), s.number("autoswitch.account_question_follow_every_s").unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("autoswitch.account_question_follow_every_s")));
        if !(window > 0.0 && every > 0.0 && window.is_finite() && every.is_finite()) {
            return;
        }
        // Exit immediately without sleeping, locking, or reading autoswitch.json when no move happened inside the window.
        let start = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
        if alias_moved_ago(root, &s, start).is_none_or(|ago| ago >= window) {
            return;
        }
        // Bounded by the window over the shortest step, whatever the clock does.
        for _ in 0..=(window / follow_wait(0.0, every)).ceil().min(100_000.0) as u64 {
            let at = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            let step = follow_wait(alias_moved_ago(root, &s, at).unwrap_or(f64::MAX), every);
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let (st, _) = self.wake.wait_timeout_while(st, safe_secs(step, 3600.0, 0.0), |x| !x.stopped && x.kicks == mine)
                .unwrap_or_else(|e| e.into_inner());
            if st.stopped || st.kicks != mine || end.is_some_and(|end| Instant::now() >= end) {
                return;
            }
            drop(st);
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            let Ok(s) = Settings::load(root) else { return };
            let win = s.number("autoswitch.account_question_follow_s").unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("autoswitch.account_question_follow_s"));
            if !(win > 0.0 && win.is_finite()) {
                return;
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| look_loaded(root, s, seams, now, win))) {
                Ok(true) => {}
                Ok(false) => return,
                Err(payload) => {
                    let (kind, _) = panic_words(payload.as_ref());
                    drop(payload);
                    if let Ok(s) = Settings::load(root) {
                        append_log_line(&log_path(root, &s), now, &format!("look: the account question look a kick follows failed ({kind})"));
                    }
                    return;
                }
            }
        }
    }
}

/// The head of the log line a pass a wall look started writes.
pub const WALL_HEAD: &str = "look: the account is due to be left before its weekly wall";

enum WallLook { Again, Away, Passed }

/// One look (`Kicker::watch_wall`) under the pass lock (a pass holding it answers for itself), then a pass when one is due. It
/// has no caller, so like a kick it moves no seat.
fn wall_look(root: &Path, seams: &dyn Seams, now: f64) -> WallLook {
    let Ok(s) = Settings::load(root) else { return WallLook::Away };
    let near = {
        let lock = state_dir(root).join("autoswitch.lock.lock");
        let _held = match LockGuard::try_exclusive(&lock) {
            Ok(held) => held,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return WallLook::Again,
            Err(_) => return WallLook::Away,
        };
        let mut pass = Pass::new(root, s, seams, now, false);
        let near = pass.look_at_wall();
        pass.flush(&mut Vec::new());
        near
    };
    if !near.due { return if near.close { WallLook::Again } else { WallLook::Away }; }
    let Ok(s) = Settings::load(root) else { return WallLook::Away };
    run_loaded(root, s, seams, now, false, None, None, false, WALL_HEAD);
    WallLook::Passed
}

/// Whether the fleet home moved so lately that its seats are still looked at for the question (`autoswitch.account_question_follow_s`).
fn moved_lately(root: &Path) -> bool {
    let Ok(s) = Settings::load(root) else { return false };
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
    s.number("autoswitch.account_question_follow_s").is_some_and(|window| alias_moved_ago(root, &s, now).is_some_and(|ago| ago < window))
}

/// Seconds since the fleet home alias symlink last moved, or None when no alias exists.
fn alias_moved_ago(root: &Path, s: &Settings, now: f64) -> Option<f64> {
    let raw = s.text("accounts.fleet_home_path");
    if raw.is_empty() {
        return None;
    }
    let fleet = root.parent().unwrap_or(root).to_string_lossy().into_owned();
    let alias = crate::meters::expand(&raw.replace("{fleet}", &fleet));
    let moved = alias.symlink_metadata().ok()?.mtime() as f64;
    Some(now - moved)
}

/// Seconds to the next look `ago` seconds after the move: a quarter of `ago`, from a quarter of `every` up to
/// `every` (`autoswitch.account_question_follow_every_s`).
fn follow_wait(ago: f64, every: f64) -> f64 {
    (ago / 4.0).clamp(every / 4.0, every)
}

/// The head of the log line a kick's question look writes when it said anything.
pub const LOOK_HEAD: &str = "look: the fleet home moved";

/// One look after the move (`Kicker::follow_questions`) -> whether the fleet home still moved less than `window` ago. Under
/// the pass lock (a pass holding it skips this look, not the window), the move's own step and nothing else; its line goes
/// to the log only when it said something.
fn look_loaded(root: &Path, s: Settings, seams: &dyn Seams, now: f64, window: f64) -> bool {
    if alias_moved_ago(root, &s, now).is_none_or(|ago| ago >= window) {
        return false;
    }
    let log = log_path(root, &s);
    let lock = state_dir(root).join(format!("{}.lock", s.text("autoswitch.lock_file")));
    let _held = match LockGuard::try_exclusive(&lock) {
        Ok(held) => held,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            append_log_line(&log, now, &format!("{LOOK_HEAD}: this look read no pane, another pass holds the lock"));
            return true;
        }
        Err(_) => return false,
    };
    let mut pass = Pass::new(root, s, seams, now, false);
    let Some(moved) = pass.alias().and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64) else { return false };
    let ago = now - moved;
    if ago >= window {
        return false;
    }
    let mut lines = pass.move_step();
    pass.flush(&mut lines);
    if !lines.is_empty() {
        append_log_line(&log, now, &format!("{LOOK_HEAD} {ago:.0}s ago: {}", lines.join("; ")));
    }
    true
}

fn parse_args(args: &[String]) -> Result<(bool, Option<f64>, Option<f64>), CliAnswer> {
    if args.first().is_some_and(|a| ["-h", "--help", "help"].contains(&a.as_str())) { return Err(CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect())); }
    let (mut dry, mut threshold, mut assume, mut it) = (false, None, None, args.iter());
    while let Some(word) = it.next() {
        match word.as_str() {
            "--dry-run" => dry = true,
            "--threshold" | "--assume-pct" => {
                let Some(v) = it.next() else { return Err(refuse(format!("{word:?} is not a word it takes"))) };
                let Ok(n) = v.parse::<f64>() else { return Err(refuse(format!("{word} takes a number"))) };
                if word == "--threshold" { threshold = Some(n) } else { assume = Some(n) }
            }
            "--install-units" | "--install" => return Err(CliAnswer::refuse(2, "fleet autoswitch: --install-units refused: the release door renders fleet-autoswitch's units (routes.json timers autoswitch); there is no installer here".into())),
            _ => return Err(refuse(format!("{word:?} is not a word it takes"))),
        }
    }
    if assume.is_some() && !dry { return Err(refuse("--assume-pct needs --dry-run".into())); }
    Ok((dry, threshold, assume))
}

pub fn run(root: &Path, args: &[String], now: f64, seams: &dyn Seams) -> CliAnswer {
    let (dry, threshold, assume) = match parse_args(args) { Ok(p) => p, Err(ans) => return ans };
    let s = match Settings::load(root) { Ok(s) => s, Err(why) => return CliAnswer::refuse(1, format!("fleet autoswitch: UNKNOWN: {why}")) };
    run_loaded(root, s, seams, now, dry, threshold, assume, true, "pass")
}

pub const KICK_HEAD: &str = "kick: a limit refusal started this pass";

/// One pass under the lock. `moves`: whether it may move a running seat (`may_move_seats`). A dry run writes
/// nothing.
#[allow(clippy::too_many_arguments)]
fn run_loaded(root: &Path, s: Settings, seams: &dyn Seams, now: f64, dry: bool, threshold: Option<f64>, assume: Option<f64>, moves: bool, log_as: &str) -> CliAnswer {
    let log = log_path(root, &s);
    let _held = if dry {
        None
    } else {
        let dir = state_dir(root);
        let lock = dir.join("autoswitch.lock.lock");
        if let Err(e) = fleetd_infra::fs::create_private_dirs(&dir) { return CliAnswer::refuse(1, format!("fleet autoswitch: the state dir did not take: {e}")); }
        match LockGuard::try_exclusive(&lock) {
            Ok(held) => Some(held),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return CliAnswer::out(0, vec!["fleet autoswitch: another pass holds the lock; skipping this one".into()]),
            Err(e) => return CliAnswer::refuse(1, format!("fleet autoswitch: the lock {} did not take: {e}", lock.display())),
        }
    };
    // A live pass reads the preceding pass's state only after it holds the same lock through flush.
    let mut pass = Pass::new(root, s, seams, now, dry);
    pass.moves = moves;
    let mut lines = Vec::new();
    pass.warn_unreadable_state(&mut lines);
    lines.extend(pass.claude(threshold, if dry { assume } else { None }));
    lines.extend(agy::pass(&mut pass));
    lines.extend(pace::codex(&mut pass));
    lines.extend(rehearse::check_blind(&mut pass));
    if !dry {
        pass.flush(&mut lines);
        append_log_line(&log, now, &format!("{log_as}: {}", if lines.is_empty() { "nothing to say".to_owned() } else { lines.join("; ") }));
    }
    CliAnswer::out(0, lines)
}

fn state_dir(root: &Path) -> PathBuf {
    root.join(".state")
}

fn refuse(note: String) -> CliAnswer {
    CliAnswer { lines: vec![], notes: vec![format!("fleet autoswitch: {note}"), USAGE.into()], rc: 2 }
}

/// A held reading from the usage reader's record: (percent, reset, at).
type HeldReading = (f64, Option<f64>, f64);
/// An off-home config dir's seats and their sessions (seat -> session).
type OffHome = (Vec<String>, BTreeMap<String, Option<String>>);
type PassCensus = Result<(Vec<Proc>, Option<String>), String>;
type PassRecords = Result<Vec<(String, Value)>, String>;
type PassModes = Result<BTreeMap<String, crate::modes::Mode>, String>;

/// Drops the pass-scoped census window on the current thread when [`Pass`] ends, without implementing `Drop`
/// directly on `Pass` (callers move non-Copy fields like `p.s` out of `Pass`).
struct PassScope<'a>(&'a dyn Seams);

impl Drop for PassScope<'_> {
    fn drop(&mut self) {
        self.0.end_pass();
    }
}

/// One pass: its settings, rule, seams, clock and the state file it merges into.
pub struct Pass<'a> {
    pub root: PathBuf,
    pub s: Settings,
    pub rule: Rule,
    pub seams: &'a dyn Seams,
    _pass_scope: PassScope<'a>,
    pub now: f64,
    pub dry: bool,
    /// Whether this pass may move a running seat (`may_move_seats`); a pass that may not says which move waited.
    pub moves: bool,
    state: Map<String, Value>,
    state_readable: bool,
    /// Why the state file did not read at the pass's start (None when it read); carried into the unreadable warning.
    state_err: Option<String>,
    dirty: BTreeSet<String>,
    /// Per-pass read caches shared across stages (dialogs, refusals, off-home, helpers, agy, pace) and invalidated on
    /// every seam mutation so steady-state passes walk /proc, seat records, and switch modes once instead of 4x+.
    pass_census: std::cell::RefCell<Option<PassCensus>>,
    pass_records: std::cell::RefCell<Option<PassRecords>>,
    pass_modes: std::cell::RefCell<Option<PassModes>>,
    pass_inputs: std::cell::RefCell<Option<std::sync::Arc<crate::capacity::Inputs>>>,
}

const HEADROOM_PAGED: &str = "headroom_paged";
/// The state keys of the last `switchrule.excluded_homes` that read, and of whether one that does not was said.
const EXCLUDED_READ: &str = "excluded_homes_read";
const EXCLUDED_UNREAD: &str = "excluded_homes_unread_said";
/// The state key of a switch left unrecorded pass after pass: its target, the passes running, since when, and whether it paged.
const STREAK: &str = "unrecorded_streak";
/// Each held dialog debt's last said (debt, reason), so the line is said once per change (`Pass::dialogs`).
const HELD_SAID: &str = "dialog_held_said";
pub(super) const RETIRING: &str = "retiring account";

impl<'a> Pass<'a> {
    pub fn new(root: &Path, s: Settings, seams: &'a dyn Seams, now: f64, dry: bool) -> Pass<'a> {
        seams.begin_pass();
        let rule = Rule::of(&s);
        let mut p = Pass {
            root: root.to_path_buf(), s, rule, seams, _pass_scope: PassScope(seams), now, dry, moves: true,
            state: Map::new(), state_readable: false, state_err: None, dirty: BTreeSet::new(),
            pass_census: std::cell::RefCell::new(None),
            pass_records: std::cell::RefCell::new(None),
            pass_modes: std::cell::RefCell::new(None),
            pass_inputs: std::cell::RefCell::new(None),
        };
        // Switching still treats unreadable state as empty; only deduplicated delivery needs to tell them apart.
        match p.read_state(&p.state_path()) {
            Ok(doc) => {
                p.state = doc;
                p.state_readable = true;
            }
            Err(e) => p.state_err = Some(e),
        }
        p.hold_out();
        p
    }

    /// AN EXCLUSION LIST THAT DOES NOT READ HOLDS OUT WHAT IT LAST HELD. `switchrule.excluded_homes` set to something
    /// that is no list of words read as empty, so the next wall could move the fleet home onto an excluded account. The
    /// move itself never waits for the list: every seat would stand at the wall. So the last list read is kept in the
    /// state file and stands in until the setting reads again.
    fn hold_out(&mut self) {
        let list = self.s.get("switchrule.excluded_homes");
        if !fleetd_seats::accountpage::words_read(&list) {
            for email in self.get(EXCLUDED_READ).as_array().into_iter().flatten().filter_map(Value::as_str).filter(|w| *w != "none").map(str::to_owned).collect::<Vec<_>>() {
                if !self.rule.excluded(&email) { self.rule.excluded.push(email); }
            }
        } else if self.state_readable {
            if *self.get(EXCLUDED_READ) != list && !(self.get(EXCLUDED_READ).is_null() && list == json!([])) { self.set(EXCLUDED_READ, list); }
            if !self.get(EXCLUDED_UNREAD).is_null() { self.set(EXCLUDED_UNREAD, Value::Null); }
        }
    }

    /// The line for an exclusion list that does not read, once until it reads again.
    fn unread_exclusions(&mut self) -> Option<String> {
        if fleetd_seats::accountpage::words_read(&self.s.get("switchrule.excluded_homes")) || *self.get(EXCLUDED_UNREAD) == true { return None; }
        self.set(EXCLUDED_UNREAD, json!(true));
        Some(format!("the list of excluded accounts did not read (switchrule.excluded_homes): the switch goes on and holds out {}",
            if self.rule.excluded.is_empty() { "nobody, for no earlier list is kept".to_owned() } else { format!("those it last read: {}", self.rule.excluded.join(", ")) }))
    }

    pub fn state_dir(&self) -> PathBuf {
        state_dir(&self.root)
    }

    fn state_path(&self) -> PathBuf {
        self.state_dir().join(self.s.text("autoswitch.state_file"))
    }

    fn read_state(&self, path: &Path) -> Result<Map<String, Value>, String> {
        match fleetd_infra::filecache::read_bounded(path, self.bytes("autoswitch.state_max_bytes")) {
            Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
                Ok(Value::Object(m)) => Ok(m),
                Ok(_) => Err("not a JSON object".into()),
                Err(e) => Err(format!("existing state unreadable: {e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(format!("existing state unreadable: {e}")),
        }
    }

    pub fn get(&self, key: &str) -> &Value {
        self.state.get(key).unwrap_or(&Value::Null)
    }

    pub(super) fn pass_census_with_gap(&self) -> Result<(Vec<Proc>, Option<String>), String> {
        let mut slot = self.pass_census.borrow_mut();
        if let Some(cached) = slot.as_ref() {
            return cached.clone();
        }
        let fresh = self.seams.census_with_gap();
        *slot = Some(fresh.clone());
        fresh
    }

    pub(super) fn pass_census(&self) -> Result<Vec<Proc>, String> {
        self.pass_census_with_gap().map(|(procs, _)| procs)
    }

    pub(super) fn pass_records(&self) -> Result<Vec<(String, Value)>, String> {
        let mut slot = self.pass_records.borrow_mut();
        if let Some(cached) = slot.as_ref() {
            return cached.clone();
        }
        let fresh = self.seams.records();
        *slot = Some(fresh.clone());
        fresh
    }

    pub(super) fn pass_switch_modes(&self) -> Result<BTreeMap<String, crate::modes::Mode>, String> {
        let mut slot = self.pass_modes.borrow_mut();
        if let Some(cached) = slot.as_ref() {
            return cached.clone();
        }
        let fresh = crate::reading::switch_modes_at(&self.root, self.now);
        *slot = Some(fresh.clone());
        fresh
    }

    pub(super) fn pass_inputs(&self) -> std::sync::Arc<crate::capacity::Inputs> {
        let mut slot = self.pass_inputs.borrow_mut();
        if let Some(cached) = slot.as_ref() {
            return std::sync::Arc::clone(cached);
        }
        let fresh = std::sync::Arc::new(crate::capacity::Inputs::load(&self.root, self.now));
        *slot = Some(std::sync::Arc::clone(&fresh));
        fresh
    }

    pub(super) fn invalidate_pass_reads(&self) {
        self.pass_census.borrow_mut().take();
        self.pass_records.borrow_mut().take();
        self.pass_modes.borrow_mut().take();
        self.pass_inputs.borrow_mut().take();
        self.seams.invalidate_pass();
    }

    /// Merge one key into the state file at the pass's end; a dry pass or unchanged value writes nothing.
    pub fn set(&mut self, key: &str, value: Value) {
        if !self.dry && self.state.get(key) != Some(&value) {
            self.state.insert(key.into(), value);
            self.dirty.insert(key.into());
        }
    }

    // writes: fleet's own
    fn flush(&mut self, lines: &mut Vec<String>) {
        if self.dirty.is_empty() {
            return;
        }
        let path = self.state_path();
        let written = self.read_state(&path).and_then(|mut doc| {
            for k in &self.dirty {
                doc.insert(k.clone(), self.state[k].clone());
            }
            let bytes = serde_json::to_vec_pretty(&doc).unwrap_or_default();
            replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
        });
        if let Err(e) = written {
            lines.push(format!("state: {} NOT written ({e}); the switch stands", path.display()));
            if self.dirty.contains(HEADROOM_PAGED) && self.headroom_paged() {
                lines.push("headroom page delivered, but the latch was not saved; a later pass may page again".into());
            }
        }
        self.dirty.clear();
    }

    pub fn bytes(&self, key: &str) -> u64 {
        self.s.number(key).unwrap_or_default().max(0.0) as u64
    }

    pub fn num(&self, key: &str) -> f64 {
        self.s.number(key).unwrap_or_default()
    }

    /// A path setting: {fleet} is the fleet home (the state root's parent), ~ the user's.
    pub fn expand(&self, key: &str) -> PathBuf {
        let fleet = self.root.parent().unwrap_or(&self.root).to_string_lossy().into_owned();
        crate::meters::expand(&self.s.text(key).replace("{fleet}", &fleet))
    }

    pub fn say(&self, text: &str) -> String {
        if self.dry {
            return "would post".into();
        }
        match self.seams.say(&self.s.text("autoswitch.chat_room"), text, None, None) {
            Ok(()) => "posted".into(),
            Err(e) => format!("post failed ({e})"),
        }
    }

    /// The dedupe latch for the unreadable-state warning: a sibling marker OUTSIDE the state file (the file is the
    /// thing that does not read, so nothing in it can hold the latch), `<state_file>.unreadable-warned` in the state dir.
    fn unreadable_warned_path(&self) -> PathBuf {
        self.state_dir().join(format!("{}.unreadable-warned", self.s.text("autoswitch.state_file")))
    }

    /// One private health warning per unreadable stretch of passes: while the state file does not read, headroom and
    /// login pages are suppressed into a pass line only — a silent failure — so the room hears it once. The latch is
    /// the sibling marker, so repeated unreadable passes post once and one good read re-arms it; a dry pass writes no
    /// marker, clears none and posts no row. No phone page, no account details, no change to HEADROOM_PAGED or to
    /// candidate eligibility. A marker write that fails after the post is said in the pass's lines, not hidden.
    // writes: fleet's own
    pub fn warn_unreadable_state(&self, lines: &mut Vec<String>) {
        if self.dry {
            return;
        }
        let marker = self.unreadable_warned_path();
        if self.state_readable {
            if std::fs::symlink_metadata(&marker).is_ok() {
                if let Err(e) = std::fs::remove_file(&marker) {
                    lines.push(format!("state unreadable warning latch {} did not clear ({e}); the next unreadable pass may stay quiet", marker.display()));
                }
            }
            return;
        }
        if std::fs::symlink_metadata(&marker).is_ok() {
            return;
        }
        let why = self.state_err.as_deref().unwrap_or("existing state unreadable");
        let text = format!("fleet-autoswitch: its state file {} does not read ({why}); headroom and login pages are suppressed until it does", self.state_path().display());
        let posted = self.say(&text);
        lines.push(format!("state unreadable warning: {posted}"));
        let body = format!("{} {why}\n", crate::clock::utc_stamp(self.now));
        if let Err(e) = replace_atomic(&marker, body.as_bytes(), ReplaceOptions { mode: 0o600 }) {
            lines.push(format!("state unreadable warning {posted}, but its latch {} was NOT written ({e}); the next unreadable pass will post again", marker.display()));
        }
    }

    fn phone_alarm_enabled(&self, class: &str) -> bool {
        !self.dry && self.s.words("autoswitch.push_alarm_classes").iter().any(|c| c == class)
    }

    /// Phone text omits full login addresses, paths, and raw diagnostic details.
    fn phone_alarm(&self, body: &str, lines: &mut Vec<String>) -> bool {
        match self.seams.page_owner(&self.s.text("autoswitch.push_title"), body) {
            Ok(receipt) => { lines.push(receipt); true }
            Err(e) => { lines.push(format!("page failed ({e})")); false }
        }
    }

    /// The owner's one page that no account can take the fleet: at a usage limit, or (`login_end`) while the fleet home's own
    /// login ends, which a sign-in always answers.
    fn page_headroom(&mut self, rows: &[Row], login_end: bool, lines: &mut Vec<String>) {
        if !self.phone_alarm_enabled("headroom") {
            return;
        }
        let logins: BTreeSet<_> = rows.iter().filter(|r| r.login_blocks_room).map(|r| r.email.as_str()).collect();
        let actionable = login_end || !logins.is_empty();
        let prior = self.get(HEADROOM_PAGED);
        // One generic alert and at most one escalation if an owner-fixable login is later identified.
        if self.headroom_paged() && (!actionable || prior["login_action"].as_bool() == Some(true)) {
            return;
        }
        if !self.state_readable {
            lines.push("headroom page UNKNOWN: the autoswitch state did not read; no page sent".into());
            return;
        }
        let mut body = "Autoswitch reached a usage limit with no eligible destination. Nothing was switched; monitoring continues.".to_owned();
        if login_end {
            body = "The fleet's Claude login is ending and no pool account can take over yet. Nothing was switched; fleet looks again every pass. Sign in again in Orca for the account named in Fleet alerts.".into();
        } else if actionable {
            body.push_str(" Sign in again in Orca for the account named in Fleet alerts.");
            self.say(&format!("fleet-autoswitch: Sign in again in Orca for {} to make a pool account with headroom available.",
                logins.iter().copied().collect::<Vec<_>>().join(", ")));
        }
        if self.phone_alarm(&body, lines) {
            self.set(HEADROOM_PAGED, if actionable { json!({"login_action": true}) } else { json!(true) });
        }
    }

    fn headroom_paged(&self) -> bool {
        let latch = self.get(HEADROOM_PAGED);
        latch.as_bool() == Some(true) || latch["login_action"].as_bool() == Some(true)
    }

    fn clear_headroom_page(&mut self) {
        if self.headroom_paged() {
            self.set(HEADROOM_PAGED, json!(false));
        }
    }

    fn page_lead(&self, seat: Option<&str>, body: &str, key: &str) -> String {
        self.page_to(seat.map(|s| self.seams.lead(s)).unwrap_or(Ok(None)), body, key)
    }

    pub(super) fn page_to(&self, lead: Result<Option<String>, String>, body: &str, key: &str) -> String {
        let room = self.s.text("autoswitch.chat_room");
        match lead {
            Ok(Some(lead)) if !resting(&self.root, &lead, self.now) => match self.seams.say(&room, body, Some(&lead), Some(key)) {
                Ok(()) => format!("page: lead {lead}"),
                Err(e) => format!("page to lead {lead} failed ({e})"),
            },
            Ok(Some(lead)) => format!("lead {lead} rests or is archived, so it is not paged by name; {}", self.say(body)),
            Ok(None) => self.say(body),
            Err(e) => format!("lead UNKNOWN ({e}); {}", self.say(body)),
        }
    }
}

/// Whether a seat rests or is archived, or its record of either will not read (fail-safe: never paged by name).
pub fn resting(root: &Path, seat: &str, now: f64) -> bool {
    use fleetd_seats::lifecycle::{read_rest, RestReading};
    let rest = read_rest(root, seat);
    if matches!(rest, RestReading::Unreadable(_)) || rest.standing(now).is_some() {
        return true;
    }
    !matches!(fleetd_seats::record::archive_live(root, seat), Ok((None, None)))
}

/// A bounded no-follow JSON read; NotFound and every other failure carried to the caller.
pub fn read_json(path: &Path, max: u64) -> Result<Value, String> {
    let bytes = fleetd_infra::filecache::read_bounded(path, max).map_err(|e| e.to_string())?;
    fleetd_infra::json::decode(&bytes).map_err(|e| e.to_string())
}

/// How long a move the host accepted may go unproved before its lead is paged: the start, the resume and its first hook
/// row land within minutes, and the timer passes every five.
const MOVE_PROOF_S: f64 = 900.0;

/// How much later an off-home account must reset than the fleet home's before the reset order moves a seat (an hour: two
/// readings of one reset differ by a minute or so).
const ORDER_MARGIN_S: f64 = 3600.0;

/// How long a reset-order move duty 2 refused waits before it is asked again.
const ORDER_RETRY_S: f64 = 1800.0;

/// The seat record field `fleet seat rehome --pin-until T --because WORDS` writes: `{until, because, ...}`, until in epoch
/// seconds. While it holds, the seat is not off-home; once it expires, the seat is moved back onto the fleet home
/// (`Pass::unpin`).
const REHOME_PIN: &str = fleetd_seats::rehome::PIN_FIELD;

/// How an off-home move ended: done, refused with the record as it was, or kept on the target after the old process was
/// stopped and the new one did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Moved {
    Done(String),
    Refused,
    Kept,
    /// Refused past the stop, and whether the old process ended did not read: nothing is started or retried.
    Unknown,
}

/// The transcript duty 2's relaunch carries for `session` from `home` (seats duty.rs `carry_session`: the project dir is
/// the seat's worktree with '/' and '.' as '-'), or None when the record names no worktree or the id is not one.
fn session_at(rec: &Value, home: &Path, session: &str) -> Option<PathBuf> {
    if session.trim().is_empty() || session.contains(['/', '\\', '\0']) || session.contains("..") {
        return None;
    }
    let wt = ["worktree", "repo"].iter().find_map(|k| rec[*k].as_str().filter(|s| !s.is_empty()))?;
    Some(home.join("projects").join(wt.replace(['/', '.'], "-")).join(format!("{session}.jsonl")))
}

/// Whether `longer` begins with every byte of `prefix` (one file, or the same length and content, or more after it),
/// read in step a block at a time, so a 1.5 GB transcript is never held whole. The same inode is proof at once.
fn holds_prefix(longer: &Path, prefix: &Path) -> std::io::Result<bool> {
    let mut l = fleetd_infra::fs::open_no_follow(longer, std::fs::OpenOptions::new().read(true), true)?;
    let mut p = fleetd_infra::fs::open_no_follow(prefix, std::fs::OpenOptions::new().read(true), true)?;
    let (a, b) = (l.metadata()?, p.metadata()?);
    if !a.is_file() || !b.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
        return Ok(true);
    }
    if a.len() < b.len() {
        return Ok(false);
    }
    let (mut lb, mut pb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = p.read(&mut pb)?;
        if n == 0 {
            return Ok(true);
        }
        l.read_exact(&mut lb[..n])?;
        if lb[..n] != pb[..n] {
            return Ok(false);
        }
    }
}

fn email_of(dir: &Path, max: u64) -> Option<String> {
    let path = dir.join(".claude.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let (stamp, settled) = transcript_stamp(&meta);
    let key = (path.clone(), max);
    if settled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.email_of.get_mut(&key) {
            if entry.stamp == stamp {
                entry.tick = tick;
                return entry.email.clone();
            }
        }
    }
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, max, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let email = doc["oauthAccount"]["emailAddress"]
        .as_str()
        .map(|s| s.trim().to_lowercase())
        .filter(|e| e.contains('@'));
    if settled && fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, ok)| ok && after == stamp) {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if !guard.email_of.contains_key(&key) && guard.email_of.len() >= EMAIL_CACHE_MAX_ENTRIES {
            if let Some(oldest) = guard.email_of.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) {
                guard.email_of.remove(&oldest);
            }
        }
        guard.email_of.insert(key, CachedEmail { tick, stamp, email: email.clone() });
    }
    email
}

/// Only the existing two-refreshers check needs the chain fingerprint. Never retain the token itself.
pub(super) struct Login {
    pub(super) live: bool,
    pub(super) refresh_digest: Option<String>,
    pub(super) refresh_until: f64,
    pub(super) plan: String,
}

pub(super) fn login(dir: &Path, now: f64, margin: f64, max: u64) -> Option<Login> {
    let doc = read_json(&dir.join(".credentials.json"), max).ok()?;
    let o = doc.get("claudeAiOauth")?.as_object()?;
    let ms = |k: &str| o.get(k).and_then(Value::as_f64).map(|v| v / 1000.0);
    Some(Login {
        live: o.get("accessToken").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) && ms("expiresAt").is_some_and(|e| e > now + margin),
        refresh_digest: o.get("refreshToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(digest),
        refresh_until: ms("refreshTokenExpiresAt").unwrap_or_default(),
        plan: o.get("subscriptionType").and_then(Value::as_str).unwrap_or_default().to_lowercase(),
    })
}

pub(super) fn real(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

/// One transcript refusal event.
#[derive(Clone, Debug)]
struct Event {
    id: String,
    at: f64,
    session: String,
    seat: Option<String>,
    reset_at: Option<f64>,
}

impl Pass<'_> {
    // -- the fleet home alias ----------------------------------------------------------------------------------------
    pub fn alias(&self) -> Option<PathBuf> {
        let raw = self.s.text("accounts.fleet_home_path");
        (!raw.is_empty()).then(|| self.expand("accounts.fleet_home_path"))
    }

    pub fn alias_target(&self) -> Option<PathBuf> {
        self.alias().filter(|a| a.symlink_metadata().is_ok()).and_then(|a| real(&a))
    }

    fn history_path(&self) -> PathBuf {
        self.root.join(self.s.text("accounts.fleet_home_history_file"))
    }

    /// Point the alias at `target` in one rename under the alias parent's lock -> (ok, detail). Only a symlink is replaced,
    /// never the owner's own ~/.claude; the prior target is recorded first (accounts.fleet_home_history_max newest first).
    // writes: fleet's own
    pub fn retarget(&self, target: &str, dry: bool) -> (bool, String) {
        let Some(alias) = self.alias() else { return (false, "accounts.fleet_home_path admits no alias".into()) };
        let Some(real_t) = Path::new(target).is_absolute().then(|| real(Path::new(target))).flatten() else {
            return (false, format!("the target {target:?} is not an absolute home path; nothing retargeted"));
        };
        let owner = crate::meters::expand(&self.s.text("autoswitch.owner_home"));
        if real(&owner).is_some_and(|o| real_t.starts_with(o)) {
            return (false, "fleet routing never targets the owner's default Claude home".into());
        }
        if !real_t.is_dir() {
            return (false, format!("the target {} is not a directory", real_t.display()));
        }
        let old = self.alias_target();
        if old.as_ref() == Some(&real_t) {
            return (true, format!("unchanged: the alias already names {}", real_t.display()));
        }
        let said = |o: &Option<PathBuf>| o.as_ref().map_or("nothing".into(), |p| p.display().to_string());
        if dry {
            return (true, format!("planned: {} -> {}", said(&old), real_t.display()));
        }
        let parent = alias.parent().unwrap_or(Path::new("/"));
        if real(parent).as_deref() != Some(parent) {
            return (false, "the alias parent must not traverse directory symlinks".into());
        }
        let _lock = match LockGuard::dir_until(parent, Instant::now(), Duration::from_millis(1)) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                return (false, "HOLD: another retarget owns the alias parent".into())
            }
            Err(e) => return (false, format!("the alias parent is unavailable ({e})")),
        };
        if alias.symlink_metadata().is_ok_and(|m| !m.file_type().is_symlink()) {
            return (false, "the alias exists but is not a symlink; not replaced".into());
        }
        let keep = self.num("accounts.fleet_home_history_max") as usize;
        if let (Some(o), true) = (&old, keep > 0) {
            let mut prior: Vec<String> = vec![o.display().to_string()];
            if let Ok(doc) = read_json(&self.history_path(), self.bytes("autoswitch.state_max_bytes")) {
                if doc["alias"].as_str() == Some(&alias.display().to_string()) {
                    prior.extend(doc["targets"].as_array().into_iter().flatten().filter_map(Value::as_str)
                        .filter(|t| *t != o.display().to_string() && Path::new(t) != real_t).map(str::to_owned));
                }
            }
            prior.truncate(keep);
            let doc = json!({"schema": 1, "alias": alias.display().to_string(), "targets": prior});
            let _ = replace_atomic(&self.history_path(), &serde_json::to_vec_pretty(&doc).unwrap_or_default(), ReplaceOptions { mode: 0o600 });
        }
        let tmp = PathBuf::from(format!("{}.autoswitch-{}", alias.display(), std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        match std::os::unix::fs::symlink(&real_t, &tmp).and_then(|()| std::fs::rename(&tmp, &alias)) {
            Ok(()) => (true, format!("retargeted: {} -> {}", said(&old), real_t.display())),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                (false, format!("the alias swap failed ({})", e.kind()))
            }
        }
    }

    // -- the readings ------------------------------------------------------------------------------------------------
    /// One account's entry in the usage reader's record.
    fn usage_entry(&self, email: &str) -> Result<Value, String> {
        let path = self.expand("planner.usage_record");
        let doc = read_json(&path, self.bytes("planner.pace_record_max_bytes")).map_err(|e| format!("the usage reader's record did not read ({e})"))?;
        let want = email.to_lowercase();
        doc["accounts"].as_object().and_then(|a| a.iter().find(|(k, _)| k.to_lowercase() == want)).map(|(_, e)| e.clone())
            .ok_or_else(|| "the usage reader holds no reading of it".into())
    }

    /// (live reading or why not, held (percent, reset, at) from the usage reader's record) for one account. A reading
    /// inside orcaread.max_age_s is MEASURED. The record is the usage reader's copy of the pane host's, taken up to
    /// usageread.interval_s after the host made it, so one past its age is looked for in the host's own before the
    /// account reads as not live.
    pub(super) fn usage(&self, email: &str) -> (Result<Reading, String>, Option<HeldReading>) {
        let (read, held) = self.usage_record(email);
        (read.or_else(|why| self.host_reading(email).map(|h| h.0).ok_or(why)), held)
    }

    /// [`Self::usage`] as the usage reader's record alone says it.
    fn usage_record(&self, email: &str) -> (Result<Reading, String>, Option<HeldReading>) {
        let e = match self.usage_entry(email) { Ok(e) => e, Err(why) => return (Err(why), None) };
        let gauge = |label: &str| e["gauges"].as_array().into_iter().flatten().find(|g| g["label"] == label).cloned().unwrap_or(Value::Null);
        let (week, five) = (gauge("7d"), gauge("5h"));
        let pct = |g: &Value| g["utilization"].as_f64().map(|u| (u * 10000.0).round() / 100.0);
        let r = Reading { percent: pct(&week), resets_at: week["reset"].as_f64(), session_percent: pct(&five),
                          session_resets_at: five["reset"].as_f64(), ..Reading::default() };
        let ok_at = e["ok_at"].as_f64();
        let held = ok_at.and_then(|at| r.percent.map(|p| (p, r.resets_at, at)));
        let fresh = ok_at.is_some_and(|at| self.now - at <= self.num("orcaread.max_age_s")) && r.percent.is_some();
        let why = e["why"].as_str().map(str::to_owned).unwrap_or_else(|| ok_at.map_or_else(|| "no fresh reading".to_owned(),
            |at| format!("the usage reader's reading is {:.0} min old, past orcaread.max_age_s", (self.now - at) / 60.0)));
        (if fresh { Ok(r) } else { Err(why) }, held)
    }

    /// The pane host's own reading of the account (orcaread.rs) and when it observed it; None when the host has none
    /// inside orcaread.max_age_s or says why not (a sign-in that ended, a rate limit).
    fn host_reading(&self, account: &str) -> Option<(Reading, f64)> {
        let rows = orcaread::account_readings(orcaread::load(&self.root, &self.s).as_ref(), &self.s, self.now);
        let row = orcaread::reading_of(&rows, "claude", &rule::measured_key(account))?;
        let window = |label: &str| row["windows"].as_array().into_iter().flatten().find(|w| w["label"] == label);
        let (week, five) = (window("7d")?, window("5h"));
        let reading = Reading { percent: Some(week["used_pct"].as_f64()?), resets_at: week["reset_at"].as_f64(),
            session_percent: five.and_then(|w| w["used_pct"].as_f64()), session_resets_at: five.and_then(|w| w["reset_at"].as_f64()),
            ..Reading::default() };
        Some((reading, row["observed_at"].as_f64()?))
    }

    /// The newest held reading of either store (this pass's own and the usage reader's record).
    fn newest_held(&self, email: &str) -> Option<HeldReading> {
        let own = &self.get("readings")[email];
        let mine = own["percent"].as_f64().map(|p| (p, own["resets_at"].as_f64(), own["at"].as_f64().unwrap_or_default()));
        [mine, self.usage(email).1].into_iter().flatten().max_by(|a, b| a.2.total_cmp(&b.2))
    }

    pub(super) fn remembered(&self, email: &str, owner: bool) -> Option<Held> {
        let held = self.newest_held(email);
        let seen = owner.then(|| rule::observed(&self.s.words("capacity.observed_readings"), email, held.map(|h| h.2),
                                                held.and_then(|h| h.1), self.now)).flatten();
        rule::classify(&self.rule, held, seen, self.now)
    }

    fn remember(&mut self, email: &str, r: &Reading) {
        if let Some(p) = r.percent {
            let mut seen = self.get("readings").as_object().cloned().unwrap_or_default();
            seen.insert(email.into(), json!({"percent": p, "session_percent": r.session_percent, "resets_at": r.resets_at, "at": self.now}));
            self.set("readings", Value::Object(seen));
        }
    }

    // -- the refusals ------------------------------------------------------------------------------------------------
    /// {session: seat} of every live Claude process whose config dir is `on` (the fleet home: the alias or its target).
    fn sessions_on(&self, procs: &[Proc], on: &[PathBuf]) -> BTreeMap<String, Option<String>> {
        procs.iter().filter(|p| p.claude && !p.child)
            .filter(|p| p.home.as_ref().is_some_and(|h| on.iter().any(|o| Path::new(h) == o || real(Path::new(h)).as_ref() == Some(o))))
            .filter_map(|p| p.session.clone().filter(|s| !s.is_empty()).map(|s| (s, p.seat.clone())))
            .collect()
    }

    /// A session's transcripts under one config home: projects/*/<session>.jsonl (or packed `.jsonl.zst`) and its subagents'.
    fn session_files(home: &Path, session: &str, subagents: bool) -> Vec<PathBuf> {
        if session.is_empty() || session == "." || session == ".." || session.contains(['/', '\\', '\0']) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for dir in std::fs::read_dir(home.join("projects")).into_iter().flatten().flatten() {
            let p = dir.path();
            if let Some((main, _)) = fleetd_infra::transcript::in_folder(&p, session) {
                out.push(main);
            }
            if subagents {
                let sub_dir = p.join(session).join("subagents");
                let mut stems = BTreeSet::new();
                for f in std::fs::read_dir(&sub_dir).into_iter().flatten().flatten() {
                    if let Some(stem) = f.file_name().to_str().and_then(fleetd_infra::transcript::stem) {
                        stems.insert(stem.to_owned());
                    }
                }
                for stem in stems {
                    if let Some((sub, _)) = fleetd_infra::transcript::in_folder(&sub_dir, &stem) {
                        out.push(sub);
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// Rows whose raw line holds `needle`, past the path's durable cursor ({dev, ino, offset}) or a first-sight tail of
    /// `max` bytes (its first, partial row dropped). The cursor lands after the last COMPLETE row: a row still being
    /// written is read whole next pass. A held cursor reads on to the end of the file, one bounded line at a time, and a
    /// cursor more than `fleetd.ledger_line_max_bytes` behind starts from the newest tail instead. A window that holds no
    /// complete row starts inside one row longer than `max`: the read widens back to that row's start, or, when the row
    /// itself is past the line bound, skips it. A skipped row is named once in the third answer, never silently dropped.
    fn tail_rows(path: &Path, max: u64, needle: &str, cursor: Option<&Value>) -> Result<(Vec<Value>, Value, Option<String>), String> {
        let kind = |e: std::io::Error| format!("{:?}", e.kind());
        let packed = fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path);
        let (mut f, m, dev, ino) = if packed {
            let disk = std::fs::symlink_metadata(path).map_err(kind)?;
            if !disk.file_type().is_file() {
                return Err("InvalidInput".into());
            }
            let f = fleetd_infra::transcript::open_own(path).map_err(kind)?;
            let m = f.metadata().map_err(kind)?;
            (f, m, disk.dev(), disk.ino())
        } else {
            let f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
            let m = f.metadata().map_err(kind)?;
            if !m.is_file() {
                return Err("InvalidInput".into());
            }
            let (dev, ino) = (m.dev(), m.ino());
            (f, m, dev, ino)
        };
        let line_max = fleetd_infra::lines::line_max() as u64;
        let held = cursor.filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
            .and_then(|c| c["offset"].as_u64()).filter(|o| *o <= m.len() && m.len() - *o <= line_max);
        if let Some(from) = held {
            if from == m.len() {
                return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": from}), None));
            }
            // Resume after the last complete row and read on to the end: one pass catches up however far behind it is.
            let (rows, offset, over) = Self::stream_rows(f, from, needle, false)?;
            return Ok((rows, json!({"dev": dev, "ino": ino, "offset": offset}), Self::over_problem(over, line_max)));
        }
        let begin = m.len().saturating_sub(max);
        let mut data = Vec::new();
        f.seek(SeekFrom::Start(begin)).map_err(kind)?;
        (&mut f).take(max).read_to_end(&mut data).map_err(kind)?;
        let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
        let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
        if start < complete {
            let rows = data[start..complete].split(|b| *b == b'\n').filter(|l| std::str::from_utf8(l).is_ok_and(|s| s.contains(needle)))
                .filter_map(|l| serde_json::from_slice::<Value>(l).ok()).filter(Value::is_object).collect();
            return Ok((rows, json!({"dev": dev, "ino": ino, "offset": begin + complete as u64}), None));
        }
        // No complete row in the window: it starts inside one row longer than `max` (the newest row). Read from that
        // row's start, or, when even that is past the line bound, skip the rest of it and read the rows behind.
        let (from, skip) = if begin == 0 {
            (0, false)
        } else if data.first() == Some(&b'\n') {
            (begin + 1, false)
        } else {
            match Self::line_start(&f, begin, line_max) {
                Ok(from) => (from, false),
                Err(_) => (begin, true),
            }
        };
        let (rows, offset, over) = Self::stream_rows(f, from, needle, skip)?;
        Ok((rows, json!({"dev": dev, "ino": ino, "offset": offset}), Self::over_problem(over, line_max)))
    }

    /// `f`'s rows from `from` to the end of the file, one bounded line at a time -> (rows, offset after the last COMPLETE
    /// row, rows past the line bound skipped). A row past `fleetd.ledger_line_max_bytes` is consumed and counted, never
    /// held, so it can neither blind the read nor be read again. `skip` first drops the rest of the line at `from`, a
    /// window that began inside it.
    fn stream_rows(f: std::fs::File, from: u64, needle: &str, skip: bool) -> Result<(Vec<Value>, u64, u64), String> {
        let kind = |e: std::io::Error| format!("{:?}", e.kind());
        let mut lines = fleetd_infra::lines::Lines::from_offset(f, from).map_err(kind)?;
        let (mut rows, mut offset, mut over) = (Vec::new(), from, 0u64);
        if skip {
            over += 1;
            offset += lines.skip_line().map_err(kind)?;
        }
        while let Some(line) = lines.next_line().map_err(kind)? {
            if line.over_long {
                over += 1;
                offset = line.at + line.len;
                continue;
            }
            if !line.terminated {
                break;
            }
            offset = line.at + line.len;
            if std::str::from_utf8(line.bytes()).is_ok_and(|s| s.contains(needle)) {
                if let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) {
                    if v.is_object() {
                        rows.push(v);
                    }
                }
            }
        }
        Ok((rows, offset, over))
    }

    /// The one problem line for rows past the line bound, or None.
    fn over_problem(over: u64, line_max: u64) -> Option<String> {
        (over > 0).then(|| format!("{over} transcript row(s) past fleetd.ledger_line_max_bytes ({line_max}) skipped"))
    }

    /// The start of the line holding byte `at`: after the last newline before it, scanned back at most `line_max` bytes.
    /// A line longer than that answers Err, so the caller skips it instead of cutting or dropping it.
    fn line_start(f: &std::fs::File, at: u64, line_max: u64) -> Result<u64, String> {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 64 << 10];
        let (mut end, floor) = (at, at.saturating_sub(line_max));
        while end > floor {
            let len = (end - floor).min(buf.len() as u64) as usize;
            let from = end - len as u64;
            f.read_exact_at(&mut buf[..len], from).map_err(|e| format!("{:?}", e.kind()))?;
            if let Some(i) = buf[..len].iter().rposition(|b| *b == b'\n') {
                return Ok(from + i as u64 + 1);
            }
            end = from;
        }
        if floor == 0 { Ok(0) } else { Err(format!("line past fleetd.ledger_line_max_bytes ({line_max})")) }
    }

    /// New refusal events of `sessions` under `home` since `floor`; unread transcripts named in `problems`.
    fn session_refusals(&mut self, home: &Path, sessions: &BTreeMap<String, Option<String>>, floor: f64, problems: &mut Vec<String>) -> Vec<Event> {
        const REFUSAL_CURSOR_MIN_HOLD_S: f64 = 3600.0;
        const REFUSAL_CURSOR_MAX_ENTRIES: usize = 512;
        let words = self.s.words("autoswitch.refusal_words");
        let refusal_max = self.bytes("autoswitch.refusal_tail_bytes");
        let helper_words: Vec<String> = helpers::HELPER_REFUSAL_WORDS.iter().map(|s| (*s).to_owned()).collect();
        let fused = FusedTailTargets {
            resume_max: self.bytes("autoswitch.resume_tail_bytes"),
            helper_words_key: fleetd_infra::crypto::sha256_hex(helper_words.join("\0").as_bytes()),
            helper_words: &helper_words,
            refusal_max,
        };
        let window = self.num("autoswitch.refusal_window_s");
        let cursor_hold = window.max(REFUSAL_CURSOR_MIN_HOLD_S);
        let mut cursors: Map<String, Value> = self.get("refusal_transcript_offsets").as_object().cloned().unwrap_or_default();
        cursors.retain(|_, c| c["at"].as_f64().is_some_and(|at| self.now - at <= cursor_hold));
        let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
        for (session, seat) in sessions {
            let name = seat.clone().unwrap_or_else(|| session.chars().take(8).collect());
            let paths = Self::session_files(home, session, true);
            if paths.is_empty() {
                problems.push(format!("{name}: no hook-bound transcript"));
            }
            for path in paths {
                if path.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .is_some_and(|d| d.as_secs_f64() < floor) {
                    continue;
                }
                let raw_key = path.display().to_string();
                let key = std::fs::canonicalize(&path).map_or_else(|_| raw_key.clone(), |p| p.display().to_string());
                let held_cursor = cursors.get(&key).or_else(|| cursors.get(&raw_key));
                let rows = match cached_refusal_rows(&path, refusal_max, held_cursor, &fused) {
                    Ok((rows, mut c, problem)) => {
                        if let Some(p) = problem {
                            problems.push(format!("{name}: {p}"));
                        }
                        c["at"] = json!(self.now);
                        if raw_key != key {
                            cursors.remove(&raw_key);
                        }
                        cursors.insert(key.clone(), c);
                        rows
                    }
                    Err(e) => {
                        problems.push(format!("{name}: transcript unreadable ({e})"));
                        continue;
                    }
                };
                for row in rows {
                    let at = row["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64());
                    let Some(at) = at.filter(|a| floor <= *a && *a <= self.now) else { continue };
                    let text = error_text(&row);
                    if row["type"] != "assistant" || row["isApiErrorMessage"] != true
                        || !rule::is_refusal(&words, &text, row["error"].as_str(), row["apiErrorStatus"].as_i64()) {
                        continue;
                    }
                    let id = row["message"]["id"].as_str().or(row["uuid"].as_str()).map_or_else(|| format!("{key}@{at}"), str::to_owned);
                    if seen.insert(id.clone()) {
                        out.push(Event { id, at, session: session.clone(), seat: seat.clone(), reset_at: reset_said(&self.s, &text, self.now) });
                    }
                }
            }
        }
        if cursors.len() > REFUSAL_CURSOR_MAX_ENTRIES {
            let mut by_age: Vec<(String, f64)> = cursors.iter().map(|(k, v)| (k.clone(), v["at"].as_f64().unwrap_or(0.0))).collect();
            by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (old_k, _) in by_age.into_iter().take(cursors.len() - REFUSAL_CURSOR_MAX_ENTRIES) {
                cursors.remove(&old_k);
            }
        }
        self.set("refusal_transcript_offsets", Value::Object(cursors));
        out.sort_by(|a, b| a.at.total_cmp(&b.at));
        out
    }

    /// The limit refusal `session` stands at, as (its id, when): the last message of its own thread is the vendor's refusal, so
    /// no turn runs and the work it broke off is owed a line. A later message, whoever sent it, starts a turn by itself. The
    /// transcript is read without moving the durable refusal cursors.
    fn walled_at(&self, home: &Path, session: &str) -> Option<(String, f64)> {
        let (last, at) = self.last_word(home, session)?;
        let refused = last["type"] == "assistant" && last["isApiErrorMessage"] == true
            && rule::is_refusal(&self.s.words("autoswitch.refusal_words"), &error_text(&last), last["error"].as_str(), last["apiErrorStatus"].as_i64());
        let id = last["uuid"].as_str().or(last["message"]["id"].as_str())?;
        refused.then(|| (id.to_owned(), at))
    }

    /// The newest message of `session`'s own thread, by its own time and not by its place: a conversation copied to another
    /// account has older rows written again behind the refusal (Claude Code 2.1.348).
    fn last_word(&self, home: &Path, session: &str) -> Option<(Value, f64)> {
        let max = self.bytes("autoswitch.refusal_tail_bytes");
        Self::session_files(home, session, false).iter().filter_map(|path| {
            cached_last_word(path, max).ok()?
        }).max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The newest message of `session` is a turn's own work, a reply or a tool's result: it went on since its limit dialog.
    fn went_on(&self, home: &Path, session: &str) -> bool {
        self.last_word(home, session).is_some_and(|(row, _)| if row["type"] == "assistant" { row["isApiErrorMessage"] != true } else {
            row["message"]["content"].as_array().is_some_and(|parts| parts.iter().any(|p| p["type"] == "tool_result"))
        })
    }

    fn cached(&mut self, account: &str, fresh: Vec<Event>, floor: f64) -> Vec<Event> {
        let window = self.num("autoswitch.refusal_window_s");
        let mut all: Map<String, Value> = Map::new();
        for (which, bucket) in self.get("refusal_events").as_object().into_iter().flatten() {
            let cutoff = if which == account { floor.max(self.now - window) } else { self.now - window };
            let kept: Map<String, Value> = bucket.as_object().into_iter().flatten()
                .filter(|(_, e)| e["at"].as_f64().is_some_and(|at| cutoff <= at && at <= self.now) && e["id"].is_string())
                .map(|(k, e)| (k.clone(), e.clone())).collect();
            if !kept.is_empty() {
                all.insert(which.clone(), Value::Object(kept));
            }
        }
        let mut own = all.remove(account).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        for e in fresh {
            own.entry(e.id.clone()).or_insert_with(|| json!({"id": e.id, "at": e.at, "session": e.session, "seat": e.seat, "reset_at": e.reset_at}));
        }
        let mut got: Vec<Event> = own.values().map(|e| Event { id: e["id"].as_str().unwrap_or_default().into(), at: e["at"].as_f64().unwrap_or_default(),
            session: e["session"].as_str().unwrap_or_default().into(), seat: e["seat"].as_str().map(str::to_owned), reset_at: e["reset_at"].as_f64() }).collect();
        if !own.is_empty() {
            all.insert(account.into(), Value::Object(own));
        }
        self.set("refusal_events", Value::Object(all));
        got.sort_by(|a, b| a.at.total_cmp(&b.at));
        got
    }

    fn refusal_wall(&self, got: &[Event], where_: &str) -> (Option<String>, Option<String>) {
        let Some(first) = got.first() else { return (None, None) };
        let bar = (self.num("autoswitch.refusal_min") as usize).max(1);
        let seats: BTreeSet<String> = got.iter().map(|e| e.seat.clone().unwrap_or_else(|| e.session.chars().take(8).collect())).collect();
        let said = format!("{} weekly-limit refusal(s) {where_} since {} ({})", got.len(), &crate::clock::utc_stamp(first.at)[11..],
                           seats.into_iter().collect::<Vec<_>>().join(", "));
        if got.len() < bar {
            return (None, Some(format!("{said}: under autoswitch.refusal_min {bar}, not a wall yet")));
        }
        (Some(format!("limit refused: {said}")), None)
    }

    /// Keep the refused account SPENT until the reset its refusal names (unknown: spent at any age).
    fn remember_refused(&mut self, email: &str, got: &[Event]) -> Option<f64> {
        let reset = got.last().and_then(|e| e.reset_at);
        self.remember(email, &Reading { percent: Some(100.0), resets_at: reset, ..Reading::default() });
        reset
    }

    fn account_of_home(&self, home: &Path) -> String {
        email_of(home, self.bytes("autoswitch.claude_json_max_bytes")).unwrap_or_else(|| real(home).unwrap_or(home.to_path_buf()).display().to_string())
    }
}

/// Claude Code's record of a command it ran itself, the limit menu's among them: a user row that starts no turn.
fn own_note(row: &Value) -> bool {
    let text = error_text(row);
    row["type"] == "user" && ["<command-name>/rate-limit-options<", "<local-command-"].iter().any(|own| text.trim_start().starts_with(own))
}

fn error_text(row: &Value) -> String {
    match &row["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

/// The reset a refusal's own words name: "resets in 3h12m", or "resets 5am (America/Los_Angeles)" in that zone.
fn reset_said(s: &Settings, text: &str, now: f64) -> Option<f64> {
    let low = text.to_ascii_lowercase();
    let at = low.find("resets ")? + "resets ".len();
    let rest = &low[at..];
    if let Some(span) = rest.strip_prefix("in ") {
        let (mut total, mut n) = (0.0, String::new());
        for c in span.chars() {
            match c {
                '0'..='9' => n.push(c),
                'd' | 'h' | 'm' | 's' if !n.is_empty() => {
                    total += n.parse::<f64>().unwrap_or_default() * match c { 'd' => 86400.0, 'h' => 3600.0, 'm' => 60.0, _ => 1.0 };
                    n.clear();
                }
                ' ' => {}
                _ => break,
            }
        }
        return (total > 0.0).then_some(now + total);
    }
    let clock: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == ':').collect();
    let pm = clock.ends_with("pm");
    let bare = clock.trim_end_matches("am").trim_end_matches("pm");
    let (h, m) = bare.split_once(':').unwrap_or((bare, "0"));
    let (h, m): (f64, f64) = (h.parse().ok()?, m.parse().ok()?);
    if !(clock.ends_with("am") || pm) || h > 12.0 {
        return None;
    }
    let zone_name = text[at..].split_once('(').and_then(|(_, z)| z.split_once(')')).map(|(z, _)| z.trim().to_owned())?;
    let zone = fleetd_infra::time::Zone::load(Path::new(&s.text("clock.zoneinfo_dir")), &zone_name).ok()?;
    let local = now + zone.offset_at(now as i64) as f64;
    let mut want = (local / 86400.0).floor() * 86400.0 + (h % 12.0 + if pm { 12.0 } else { 0.0 }) * 3600.0 + m * 60.0;
    if want <= local {
        want += 86400.0;
    }
    Some(want - zone.offset_at((want - zone.offset_at(now as i64) as f64) as i64) as f64)
}

/// The settings the candidate evidence is stamped with: exactly the rule keys the switch's decision reads, so a reader drops evidence when, and only when, an input to that decision changes.
pub const STAMP_KEYS: [&str; 13] = ["capacity.observed_readings", "capacity.pace.recent_window_s",
    "switchrule.blind_destination", "switchrule.excluded_homes",
    "switchrule.fallback_order", "switchrule.last_resort_homes", "switchrule.pool_plan",
    "switchrule.proof_models", "switchrule.reading_stale_pct",
    "switchrule.require_live_reading",
    "switchrule.session_wall_pct", "switchrule.week_room_pct", "switchrule.week_wall_pct"];

impl Pass<'_> {
    // -- the candidates ----------------------------------------------------------------------------------------------
    fn candidates(&mut self, accounts: &[HostAccount], retiring: &str, leaving: Option<&login_end::Leaving>) -> Vec<Row> {
        let floor = leaving.map_or(self.now + self.leave_s(), |l| l.until.max(self.now));
        let on = self.alias_target();
        let (max, margin) = (self.bytes("autoswitch.claude_json_max_bytes"), self.num("autoswitch.token_margin_s"));
        // A login chain two copies hold has two refreshers: a refresh of one breaks the other.
        let mut chains: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        let homes = accounts.iter().map(|a| PathBuf::from(&a.home)).chain(self.alias_target());
        for home in homes.filter_map(|h| real(&h)) {
            if let Some(key) = login(&home, self.now, margin, max).and_then(|l| l.refresh_digest) {
                chains.entry(key).or_default().insert(home);
            }
        }
        // Group managed ids by email so duplicate entries of one address take only a copy that reads ok.
        let any_host_reading = accounts.iter().any(|a| !a.reading.is_unread());
        let mut by_email: BTreeMap<String, Vec<&HostAccount>> = BTreeMap::new();
        for a in accounts {
            if !a.email.is_empty() {
                by_email.entry(a.email.to_lowercase()).or_default().push(a);
            }
        }
        let mut rows = Vec::new();
        for a in accounts {
            let mut row = Row {
                id: a.id.clone(),
                email: a.email.clone(),
                home: a.home.clone(),
                pool: true,
                reading_at: a.reading.updated_at(),
                host_active: a.active,
                ..Row::default()
            };
            let home = Path::new(&a.home);
            let l = (!a.home.is_empty() && home.is_dir()).then(|| login(home, self.now, margin, max)).flatten();
            let peers = by_email.get(&a.email.to_lowercase()).map(Vec::as_slice).unwrap_or(&[]);
            let host_why = host_reading_why(a, peers, any_host_reading);
            row.why = Some(if a.email == retiring && (real(home) == on || leaving.is_none_or(|l| !l.alone)) {
                RETIRING.into()
            } else if self.rule.excluded(&a.email) {
                row.excluded = true;
                "project-homed team account (excluded by owner)".into()
            } else if let Some(l) = l.as_ref().filter(|l| !l.plan.starts_with(&self.rule.pool_plan)) {
                row.pool = false;
                format!("not a {} account ({})", self.rule.pool_plan, l.plan)
            } else if let Some(why) = host_why {
                if !peers.iter().any(|p| p.reading.is_ok()) && l.is_some() && !a.email.is_empty() {
                    let mut probe = Row { pool: true, switchable: true, ..Row::default() };
                    let reading = self.usage(&a.email).0.ok().or_else(|| {
                        self.remembered(&a.email, self.rule.blind)
                            .map(|h| rule::held_reading(&self.rule, &h, &mut probe, self.now))
                    });
                    probe.w = reading.filter(|r| r.percent.is_some());
                    row.login_blocks_room = probe.w.is_some() && self.rule.verdict(&probe, false).0;
                }
                why
            } else if a.home.is_empty() || !home.is_dir() {
                "the host names no home for it".into()
            } else if l.as_ref().is_none_or(|l| l.refresh_digest.is_none() || l.refresh_until <= floor) {
                // This observation is for the owner alert only. It never makes a login-blocked row eligible.
                // An absent/unreadable login cannot establish the pool plan: do not guess which account to fix.
                if l.is_some() && !a.email.is_empty() {
                    let mut probe = Row { pool: true, switchable: true, ..Row::default() };
                    let reading = self.usage(&a.email).0.ok().or_else(|| {
                        self.remembered(&a.email, self.rule.blind)
                            .map(|h| rule::held_reading(&self.rule, &h, &mut probe, self.now))
                    });
                    probe.w = reading.filter(|r| r.percent.is_some());
                    row.login_blocks_room = probe.w.is_some() && self.rule.verdict(&probe, false).0;
                }
                match &l {
                    None => "its host home holds no login".into(),
                    Some(l) if l.refresh_digest.is_some() && l.refresh_until > self.now => format!("its own login ends {}, {}", rule::short(Some(l.refresh_until)),
                        if leaving.is_some() { "no later than the fleet home's" } else { "inside autoswitch.login_end_leave_s" }),
                    Some(_) => "its host copy has no live refresh chain".into(),
                }
            } else if let Some(others) = l.as_ref().and_then(|l| l.refresh_digest.as_ref()).and_then(|key| chains.get(key)).filter(|c| c.len() > 1) {
                format!("its chain may be shared with {} (two refreshers)", others.iter().filter(|o| real(home).as_ref() != Some(*o))
                    .map(|o| o.display().to_string()).collect::<Vec<_>>().join(", "))
            } else {
                String::new()
            });
            if row.why.as_deref() != Some("") {
                rows.push(row);
                continue;
            }
            let l = l.expect("checked above");
            row.why = None;
            row.switchable = true;
            row.switch_until = Some(l.refresh_until);
            match if l.live { self.usage(&a.email).0 } else { Err("its short sign-in token has run out (no live access token)".into()) } {
                Ok(r) => {
                    row.basis = Some(MEASURED.into());
                    self.remember(&a.email, &r);
                    row.w = Some(r);
                }
                Err(err) => match self.remembered(&a.email, false) {
                    None => {
                        row.basis = Some(UNMEASURED.into());
                        row.unmeasured = true;
                        row.why = Some(format!("unmeasured: no live token and no reading ({err})"));
                    }
                    Some(h) => {
                        row.unread = Some(err);
                        row.w = Some(rule::held_reading(&self.rule, &h, &mut row, self.now));
                    }
                },
            }
            rows.push(row);
        }
        rows
    }

    fn with_observed(&self, rows: &mut [Row]) {
        for row in rows.iter_mut().filter(|r| r.switchable && (r.unmeasured || r.basis.as_deref().is_some_and(|b| b != MEASURED))) {
            if let Some(h @ Held::Observed(_)) = self.remembered(&row.email, true) {
                row.unmeasured = false;
                row.reading_until = None;
                row.w = Some(rule::held_reading(&self.rule, &h, row, self.now));
            }
        }
    }

    fn prove_rows(&mut self, rows: &mut [Row], hard: bool, run: bool) -> Vec<String> {
        let models = self.rule.models.clone();
        let mut held = self.get("proofs").as_object().cloned().unwrap_or_default();
        let (mut lines, mut wrote) = (Vec::new(), false);
        for row in rows.iter_mut() {
            if !row.switchable || row.basis.as_deref() == Some(MEASURED) || models.is_empty()
                || row.w.is_some() && !self.rule.verdict(row, hard).0 || row.w.is_none() && !(hard && row.unmeasured) {
                continue;
            }
            let key = rule::measured_key(&row.email);
            let mut mine = held.get(&key).and_then(Value::as_object).cloned().unwrap_or_default();
            let mut answers: BTreeMap<String, Value> = BTreeMap::new();
            let held_r = self.newest_held(&row.email);
            if let Some(o) = rule::observed(&self.s.words("capacity.observed_readings"), &row.email, held_r.map(|h| h.2), held_r.and_then(|h| h.1), self.now) {
                for m in &models {
                    let pct = if o.week_pct >= self.rule.hard_wall { Some(("week", o.week_pct)) } else {
                        o.subs.get(&format!("7d-{}", m.to_lowercase())).filter(|p| **p >= self.rule.hard_wall).map(|p| (m.as_str(), *p))
                    };
                    if let Some((what, p)) = pct {
                        answers.insert(m.clone(), json!({"ok": false, "why": format!("{what} {}% used by the owner's reading ({})", rule::g(p), o.says), "at": self.now}));
                    }
                }
            }
            let mut todo = Vec::new();
            for m in &models {
                if answers.contains_key(m) {
                    continue;
                }
                let old = &mine.get(m).cloned().unwrap_or(Value::Null);
                let fresh = old["at"].as_f64().is_some_and(|at| (0.0..=self.rule.proof_fresh_s).contains(&(self.now - at)));
                let served: Vec<String> = old["served"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                if fresh && (old["ok"] == false || run && (old["ok"].is_null() || old["ok"] == true && rule::model_evidence(m, &served) == Some(true))) {
                    answers.insert(m.clone(), old.clone());
                } else {
                    todo.push(m.clone());
                }
            }
            let refused = models.iter().any(|m| answers.get(m).is_some_and(|a| a["ok"] == false));
            if !run && !refused {
                continue;
            }
            if !todo.is_empty() && !refused && self.dry {
                row.proof = Some(PENDING.into());
                row.proof_why = Some(format!("WOULD prove {} with one request each", todo.join(", ")));
                lines.push(format!("  proof {}: {}", row.email, row.proof_why.as_deref().unwrap_or_default()));
                continue;
            }
            for m in todo.iter().filter(|_| run && !refused) {
                let got = self.seams.prove(&row.home, m);
                let a = json!({"ok": got.ok, "why": got.why, "at": self.now, "served": got.served});
                answers.insert(m.clone(), a.clone());
                mine.insert(m.clone(), a);
                wrote = true;
                if got.ok == Some(false) {
                    break;
                }
            }
            let word = |a: Option<&Value>| match a.map(|a| &a["ok"]) { Some(Value::Bool(true)) => "served", Some(Value::Bool(false)) => "REFUSED", _ => "unproven" };
            let said: Vec<String> = models.iter().map(|m| format!("{m} {} ({})", word(answers.get(m)),
                answers.get(m).and_then(|a| a["why"].as_str()).unwrap_or("not run"))).collect();
            if let Some(first) = models.iter().find(|m| answers.get(*m).is_some_and(|a| a["ok"] == false)) {
                row.takeable = Some(false);
                row.proof = Some("refused".into());
                row.proof_why = Some(format!("cannot take seats on {first}: {}", answers[first]["why"].as_str().unwrap_or_default()));
            } else if models.iter().all(|m| answers.get(m).is_some_and(|a| a["ok"] == true)) {
                row.proven = true;
                row.proof = Some("proven".into());
                row.proof_why = Some(format!("proven: {}", said.join(", ")));
            } else {
                row.proof = Some("unproven".into());
                row.proof_why = Some(format!("unproven: {}", said.join(", ")));
            }
            lines.push(format!("  proof {}: {}", row.email, said.join(", ")));
            held.insert(key, Value::Object(mine));
        }
        if wrote {
            self.set("proofs", Value::Object(held));
        }
        lines
    }

    /// (target, rows, proof lines) of one pick: `blind` lets the owner's readings stand in and runs the proofs.
    fn pick_plan(&mut self, mut rows: Vec<Row>, hard: bool, blind: bool) -> (Option<usize>, Vec<Row>, Vec<String>) {
        if blind {
            self.with_observed(&mut rows);
        }
        let proofs = self.prove_rows(&mut rows, hard, blind);
        let target = rule::choose(&self.rule, &mut rows, hard, self.now);
        (target, rows, proofs)
    }

    /// Opaque keys and the switch's own reasons only, bound to the active account and the settings stamp. The host can list
    /// one account twice: its answer is the copy a switch would take, never a dead copy listed beside a living one.
    fn evidence(&self, rows: &[Row], retiring: &str) -> (Value, Value) {
        let ok: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].ok && rows[i].switchable).collect();
        let mut order: Vec<String> = Vec::new();
        for key in self.rule.rank(&ok, rows, self.now).iter().map(|&i| rule::measured_key(&rows[i].email)) {
            if !order.contains(&key) { order.push(key); }
        }
        let mut answers: BTreeMap<String, &Row> = BTreeMap::new();
        for r in rows.iter().filter(|r| !r.email.is_empty()) {
            let held = answers.entry(rule::measured_key(&r.email)).or_insert(r);
            if (r.switchable, r.ok) > (held.switchable, held.ok) { *held = r; }
        }
        let mut ends = vec![self.now + self.rule.max_age_s];
        for r in rows {
            let w = r.w.clone().unwrap_or_default();
            ends.extend([r.switch_until, w.resets_at, w.session_resets_at, w.next_reset_at].into_iter().flatten().filter(|at| *at > self.now));
            ends.extend(r.reading_until.filter(|_| r.ok));
        }
        let config = evidence::config_stamp(&self.s);
        let reasons: Map<String, Value> = answers.iter().map(|(key, r)| (key.clone(), json!(r.why))).collect();
        let evidence = json!({"v": 1, "at": self.now, "until": ends.iter().copied().fold(f64::INFINITY, f64::min), "current": rule::measured_key(retiring),
                              "config": config, "order": order, "reasons": reasons});
        let mut proven = self.get("switch_proven").as_object().cloned().unwrap_or_default();
        for (key, r) in answers.into_iter().filter(|(_, r)| r.email != retiring) {
            proven.insert(key, json!({"switchable": r.switchable, "why": if r.switchable { None } else { r.why.clone() },
                                     "at": self.now, "until": r.switch_until.filter(|_| r.switchable)}));
        }
        (evidence, Value::Object(proven))
    }

    fn row_lines(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| {
            let w = r.w.as_ref().map(|w| format!(" weekly_all {}% resets {}", w.percent.map_or("None".into(), rule::g), rule::short(w.resets_at))).unwrap_or_default();
            format!("  {:<28} {}{w}{}", r.email, if r.ok { format!("ELIGIBLE ({}){}", r.basis.as_deref().unwrap_or("?"), r.why.as_deref().filter(|w| w.contains("last_resort_homes")).map(|w| format!(": {w}")).unwrap_or_default()) } else { format!("skip: {}", r.why.as_deref().unwrap_or("None")) },
                    r.observed.as_ref().map(|o| format!("; {o}")).unwrap_or_default())
        }).collect()
    }

    /// What the pick did with switchrule.last_resort_homes, for the switch's lines and notice: the target taken as a last
    /// resort, or the last resorts passed over for it; empty when no last resort was eligible.
    fn last_resort_said(&self, rows: &[Row], t: &Row) -> String {
        if self.rule.last_resort(&t.email) {
            return format!(" {} is a last resort (switchrule.last_resort_homes), taken because no other account has room.", t.email);
        }
        let passed: Vec<&str> = rows.iter().filter(|r| r.ok && r.email != t.email && self.rule.last_resort(&r.email)).map(|r| r.email.as_str()).collect();
        if passed.is_empty() { String::new() } else { format!(" It passed over {} (switchrule.last_resort_homes): {} has room.", passed.join(", "), t.email) }
    }

    fn pick_said(r: &Row) -> String {
        let w = r.w.clone().unwrap_or_default();
        format!("{} ({}; weekly_all {}%, resets {})", r.email, r.basis.as_deref().unwrap_or("?"), w.percent.map_or("None".into(), rule::g), rule::short(w.resets_at))
    }

    fn blind_answer(t: Option<&Row>) -> String {
        match t {
            None => "no account would be taken: nothing would switch".into(),
            Some(r) if r.proof.as_deref() == Some(PENDING) => format!("WOULD {}, then select {} if every one is served (else the next in reset order)",
                r.proof_why.as_deref().unwrap_or("WOULD prove it").trim_start_matches("WOULD "), Self::pick_said(r)),
            Some(r) => format!("WOULD select {}", Self::pick_said(r)),
        }
    }

    // -- the seats ---------------------------------------------------------------------------------------------------
    /// `autoswitch.rehomed_seats_hold`: whether the owner door's mark holds a seat on its home (default true).
    fn rehome_hold_on(&self) -> bool {
        self.s.get("autoswitch.rehomed_seats_hold").as_bool() != Some(false)
    }

    /// The records that carry the owner door's mark (fleetd_seats::rehome::HOMED_FIELD), by seat; none when the hold is off
    /// or the register does not read (a move then reads the record itself, and refuses on it).
    fn rehome_holds(&self) -> BTreeMap<String, Map<String, Value>> {
        if !self.rehome_hold_on() {
            return BTreeMap::new();
        }
        self.pass_records().unwrap_or_default().into_iter()
            .filter_map(|(s, r)| r.as_object().filter(|m| m.contains_key(fleetd_seats::rehome::HOMED_FIELD) && m.get("error").is_none()).cloned().map(|m| (s, m)))
            .collect()
    }

    fn record(&self, seat: &str) -> Result<Option<Value>, String> {
        // Fresh read right before CAS mutations (move_seat / unpin) so concurrent rehome marks or pin renewals hold.
        Ok(self.seams.records()?.into_iter().find(|(s, _)| s == seat).map(|(_, r)| r))
    }

    /// Point a seat's record at `target` and relaunch it there, its session resumed and topped up from `from`, the home its
    /// live process was observed on (the record's own config_home can already name the target, or nothing). Refused
    /// before any write when `from` holds no transcript of its session (a resume there would lose every turn written on
    /// the walled home). A relaunch refused while the old process still runs puts the record back (a record naming a home
    /// the seat does not run on is a lie the next pass would act on); one that failed after the old process was stopped
    /// keeps the target, which is the only home the seat can resume on now.
    fn move_seat(&self, seat: &str, session: &str, from: &Path, target: &Path, why: &str, turn_end: bool) -> (Moved, String) {
        let rec = match self.record(seat) {
            Ok(Some(r)) if r.get("error").is_none() => r,
            Ok(_) => return (Moved::Refused, format!("seat {seat} has no record the move can read")),
            Err(e) => return (Moved::Refused, format!("the seat register did not read ({e})")),
        };
        if self.rehome_hold_on() {
            if let Some(held) = rec.as_object().and_then(|m| fleetd_seats::rehome::rehomed_onto(m, from)) {
                return (Moved::Refused, format!("{held}; nothing was written"));
            }
        }
        self.move_validated(seat, &rec, session, from, target, why, turn_end)
    }

    /// [`Self::move_seat`] over a record the caller already read and validated: the record write is a compare-and-swap
    /// against exactly that record, so a change since the caller's read (a renewed rehome pin) fails it and nothing moves.
    #[allow(clippy::too_many_arguments)]
    fn move_validated(&self, seat: &str, rec: &Value, session: &str, from: &Path, target: &Path, why: &str, turn_end: bool) -> (Moved, String) {
        let rec = rec.clone();
        // THE ONE CONVERSATION: the session its live process holds is the record's, or nothing moves; that same session is
        // carried, relaunched and proved (a stale transcript in the right home must never resume another conversation).
        let recorded = rec["session"].as_str().unwrap_or_default();
        if recorded != session {
            return (Moved::Refused, format!("its live process holds session {session} but its record names {}; nothing was written",
                                            if recorded.is_empty() { "none" } else { recorded }));
        }
        let Some(source) = session_at(&rec, from, session).filter(|p| p.is_file()) else {
            return (Moved::Refused, format!("its session {} is not on disk in {} where it runs, so nothing would carry its last turns; nothing was written",
                                            if session.is_empty() { "(none)" } else { session }, from.display()));
        };
        let mut moved = rec.clone();
        moved["launched_home"] = json!(from.display().to_string());
        // The relaunch tops up the transcript from the home it left once the old process has ended (duty 2's
        // `carry_session` over `rehomed_from`, as `fleet seat rehome` writes it), so the resume reads its last turns.
        moved["rehomed_from"] = json!(from.display().to_string());
        moved["config_home"] = json!(target.display().to_string());
        // A move onto the fleet home ends any rehome pin (`fleet seat rehome --pin-until`) and the owner door's mark: the
        // seat is home again.
        if let Some(m) = moved.as_object_mut() {
            m.remove(REHOME_PIN);
            m.remove(fleetd_seats::rehome::HOMED_FIELD);
        }
        if let Err(e) = self.seams.put_record(seat, &rec, &moved) {
            return (Moved::Refused, format!("{e}; nothing was written"));
        }
        self.invalidate_pass_reads();
        let outcome = match self.seams.relaunch(seat, &Relaunch { why: why.into(), session: Some(session.to_owned()), turn_end, ..Relaunch::default() }) {
            Ok(st) if st.ok => (Moved::Done(session.to_owned()), format!("{}; carried from {}", st.detail, source.display())),
            Ok(st) if st.queued && st.old_gone == Some(true) => (Moved::Kept, format!("{}; its record keeps {} (its session was carried there or the relaunch said why not)", st.detail, target.display())),
            Ok(st) if st.queued => (Moved::Unknown, format!("{}; its record keeps {}", st.detail, target.display())),
            other => {
                let said = other.map_or_else(|e| e, |st| st.detail);
                let back = self.seams.put_record(seat, &moved, &rec).map_or_else(|e| format!("; NOT put back ({e})"), |()| "; its record was put back".into());
                (Moved::Refused, format!("{said}{back}"))
            }
        };
        self.invalidate_pass_reads();
        outcome
    }

    /// The moves a pass started and the host accepted, proved or given up (`off_home_pending`): proved when the census shows
    /// the seat's process on the fleet home holding the session it was moved with (the success row is posted then), paged
    /// to the seat's lead when no such process shows within MOVE_PROOF_S, else still PENDING. A dry pass changes nothing.
    fn prove_moves(&mut self, alias: &Path, procs: &[Proc]) -> Vec<String> {
        let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
        if pending.is_empty() {
            return vec![];
        }
        let homes: Vec<PathBuf> = [real(alias), self.alias_target()].into_iter().flatten().collect();
        let records: BTreeMap<String, Value> = self.pass_records().map(|r| r.into_iter().collect()).unwrap_or_default();
        let hold = self.rehome_hold_on();
        let mut lines = Vec::new();
        for (seat, p) in pending.clone() {
            let (at, session) = (p["at"].as_f64().unwrap_or(self.now), p["session"].as_str().unwrap_or_default());
            let (email, why) = (p["email"].as_str().unwrap_or("?"), p["why"].as_str().unwrap_or("?"));
            let resumed = procs.iter().any(|r| r.claude && !r.child && !r.headless && r.seat.as_deref() == Some(seat.as_str())
                && r.session.as_deref() == Some(session) && !session.is_empty()
                && r.home.as_deref().and_then(|h| real(Path::new(h))).is_some_and(|h| homes.contains(&h)));
            // A STALE MOVE IS CLEARED, NEVER PAGED. The record no longer starts the seat on the fleet home: the owner door put
            // it on its own home again, or it runs on the home its record names.
            let rec = records.get(&seat).and_then(Value::as_object).filter(|r| r.get("error").is_none());
            let own = rec.and_then(|r| r.get("config_home")).and_then(Value::as_str).and_then(|h| real(Path::new(h))).filter(|h| !homes.contains(h));
            if let (false, Some(own), Some(rec)) = (resumed, own, rec) {
                let held = if hold { fleetd_seats::rehome::rehomed_onto(rec, &own) } else { None };
                let runs = procs.iter().any(|r| r.claude && !r.child && !r.headless && r.seat.as_deref() == Some(seat.as_str())
                    && r.home.as_deref().and_then(|h| real(Path::new(h))).as_deref() == Some(own.as_path()));
                if held.is_some() || runs {
                    let because = held.unwrap_or_else(|| format!("its record starts it on {} and it runs there", own.display()));
                    lines.push(format!("off home {seat}: its pending move onto the fleet home {}: {because}", if self.dry { "WOULD be cleared" } else { "is cleared" }));
                    pending.remove(&seat);
                    continue;
                }
            }
            if self.dry {
                lines.push(format!("off home {seat}: {}", if resumed { "WOULD prove its move" } else { "PENDING proof of its move" }));
                continue;
            }
            // A move queued to the turn end waits on that turn, however long: while the seat's old process still runs on the
            // home it left, the clock is not running out on it.
            let from = p["from"].as_str().and_then(|f| real(Path::new(f)));
            let waiting = p["turn_end"] == true && from.is_some() && procs.iter().any(|r| r.claude && !r.child && !r.headless
                && r.seat.as_deref() == Some(seat.as_str()) && r.home.as_deref().and_then(|h| real(Path::new(h))) == from);
            if !resumed && waiting {
                if !self.dry {
                    let mut kept = p.clone();
                    kept["at"] = json!(self.now);
                    pending.insert(seat.clone(), kept);
                }
                lines.push(format!("off home {seat}: PENDING: its move is queued to its turn end, and its process still runs on {}", p["from"].as_str().unwrap_or("?")));
                continue;
            }
            if resumed {
                lines.push(format!("off home {seat}: moved onto the fleet home, its session {session} resumed there"));
                lines.push(self.say(&format!("fleet-autoswitch: {seat} ran on {email} at its {why}; it was moved onto the fleet home and resumed its session there, so the fleet gauge covers it from now on.")));
                pending.remove(&seat);
            } else if self.now - at > MOVE_PROOF_S {
                let body = format!("fleet-autoswitch RED: {seat} was relaunched onto the fleet home off {email} ({why}), and no process of it holding session {session} showed there within {}s; it needs a look.", rule::g(MOVE_PROOF_S));
                lines.push(self.page_lead(Some(&seat), &body, &format!("{}|move-unproved", p["key"].as_str().unwrap_or(&seat))));
                pending.remove(&seat);
            } else {
                lines.push(format!("off home {seat}: PENDING until its process is seen on the fleet home holding session {session} ({}s since its start)", rule::g((self.now - at).round())));
            }
        }
        if !self.dry {
            self.set("off_home_pending", Value::Object(pending));
        }
        lines
    }

    /// The UNKNOWN-stop latch (`off_home_unknown`) is released only by proved liveness on the fleet home, never by a wall or
    /// a reset changing: the census shows exactly one live non-headless process of the seat there, so the move's outcome is
    /// read. A process still on the walled home, or none (this census names no completeness, so absence is unproved), keeps
    /// it held for its lead: a retry there could type a second stop into an unread one.
    fn release_unknown(&mut self, alias: &Path, procs: &[Proc]) -> Vec<String> {
        let homes: Vec<PathBuf> = [real(alias), self.alias_target()].into_iter().flatten().collect();
        let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
        let mut lines = Vec::new();
        for seat in held.keys().cloned().collect::<Vec<_>>() {
            let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(seat.as_str())).collect();
            let [p] = live.as_slice() else { continue };
            if !p.home.as_deref().and_then(|h| real(Path::new(h))).is_some_and(|h| homes.contains(&h)) {
                continue;
            }
            let said = format!("one process on {}, session {}", p.home.as_deref().unwrap_or("?"), p.session.as_deref().unwrap_or("?"));
            if self.dry {
                lines.push(format!("off home {seat}: its liveness reads ({said}); WOULD release its UNKNOWN hold"));
                continue;
            }
            held.remove(&seat);
            lines.push(format!("off home {seat}: its liveness reads ({said}), so its UNKNOWN hold is released"));
        }
        if !self.dry && !lines.is_empty() {
            self.set("off_home_unknown", Value::Object(held));
        }
        lines
    }

    fn off_home(&mut self, threshold: Option<f64>, onto: Result<Option<(String, f64)>, String>) -> Vec<String> {
        let cap = self.num("autoswitch.off_home_gauge_max").max(0.0) as usize;
        let Some(alias) = self.alias() else { return vec![] };
        let census = self.pass_census();
        let mut lines = Vec::new();
        if let Ok(procs) = &census {
            lines.extend(self.prove_moves(&alias, procs));
            lines.extend(self.release_unknown(&alias, procs));
        }
        let pinned = self.pins(&alias, &census, &mut lines);
        if cap == 0 {
            return lines;
        }
        let procs = match census {
            Ok(p) => p,
            Err(e) => {
                lines.push(format!("off home gauge UNKNOWN (the census is {e}): no off-home seat was read this pass"));
                return lines;
            }
        };
        let skip: Vec<PathBuf> = [real(&alias), self.alias_target()].into_iter().flatten().collect();
        let mut dirs: BTreeMap<PathBuf, OffHome> = BTreeMap::new();
        for p in procs.iter().filter(|p| p.claude && !p.child && !p.headless && !p.seat.as_ref().is_some_and(|s| pinned.contains(s))) {
            let Some(r) = p.home.as_deref().and_then(|h| real(Path::new(h))).filter(|r| !skip.contains(r) && r.is_dir()) else { continue };
            let e = dirs.entry(r).or_default();
            if let Some(seat) = p.seat.clone().filter(|s| !e.0.contains(s)) {
                e.0.push(seat);
            }
            if let Some(s) = p.session.clone().filter(|s| !s.is_empty()) {
                e.1.insert(s, p.seat.clone());
            }
        }
        if dirs.is_empty() {
            return lines;
        }
        let order: Vec<PathBuf> = dirs.keys().cloned().collect();
        let start = order.iter().position(|d| self.get("off_home_cursor").as_str() == Some(&d.display().to_string())).map_or(0, |i| i + 1);
        let picked: Vec<PathBuf> = (0..cap.min(order.len())).map(|i| order[(start + i) % order.len()].clone()).collect();
        if picked.len() < order.len() {
            lines.push(format!("off home: {} of {} account dirs gauged this pass (autoswitch.off_home_gauge_max {cap}); the rest follow on later passes", picked.len(), order.len()));
        }
        if let Some(last) = picked.last() {
            self.set("off_home_cursor", json!(last.display().to_string()));
        }
        let mv = self.s.get("autoswitch.off_home_move").as_bool() == Some(true);
        // THE OWNER DOOR HOLDS: a seat `fleet seat rehome` put on the home it runs on is project-homed there, as an
        // excluded account is: never moved by the reset order or at its wall.
        let homed_seats = self.rehome_holds();
        let mut notified = self.get("off_home_notified").as_object().cloned().unwrap_or_default();
        let (max, margin, window) = (self.bytes("autoswitch.claude_json_max_bytes"), self.num("autoswitch.token_margin_s"), self.num("autoswitch.refusal_window_s"));
        for dir in picked {
            let (seats, sessions) = dirs[&dir].clone();
            let label = if seats.is_empty() { "unnamed Claude".into() } else { seats.join(", ") };
            let Some(email) = email_of(&dir, max) else {
                lines.push(format!("off home {label} ({}): its config dir names no account: UNKNOWN, nothing moved or paged", dir.display()));
                continue;
            };
            let l = login(&dir, self.now, margin, max);
            let (reading, basis, err) = match if l.as_ref().is_some_and(|l| l.live) { self.usage(&email).0 } else { Err("no live access token".into()) } {
                Ok(r) => (Some(r), MEASURED, None),
                Err(err) => match self.remembered(&email, false) {
                    Some(h) => (Some(rule::held_reading(&self.rule, &h, &mut Row::default(), self.now)),
                                if matches!(h, Held::Reset { .. }) { "reset-since" } else { "remembered" }, None),
                    None => (None, "", Some(err)),
                },
            };
            let (mut problems, mut got) = (Vec::new(), Vec::new());
            if window > 0.0 && !self.s.words("autoswitch.refusal_words").is_empty() {
                let new = self.session_refusals(&dir, &sessions, self.now - window, &mut problems);
                if sessions.is_empty() {
                    problems.extend(seats.iter().map(|s| format!("{s}: no hook session")));
                }
                got = self.cached(&email, new, self.now - window);
            }
            let (refusal_why, refusal_note) = self.refusal_wall(&got, "off the fleet home");
            let unknown = if problems.is_empty() { String::new() } else { format!("; refusals UNKNOWN ({})", problems.join("; ")) };
            if reading.is_none() && got.is_empty() {
                lines.push(format!("off home {label} on {email}: gauge unavailable ({}): UNKNOWN, nothing moved or paged{unknown}", err.unwrap_or_default()));
                continue;
            }
            if let Some(r) = &reading {
                if basis == MEASURED {
                    self.remember(&email, r);
                }
            }
            let account_excluded = self.rule.excluded(&email);
            let homed: BTreeMap<String, String> = seats.iter()
                .filter_map(|s| homed_seats.get(s).and_then(|r| fleetd_seats::rehome::rehomed_onto(r, &dir)).map(|w| (s.clone(), w))).collect();
            let excluded = account_excluded || (!seats.is_empty() && homed.len() == seats.len());
            let why = refusal_why.clone().or_else(|| reading.as_ref().and_then(|r| self.rule.wall(r, threshold.map(|t| t * 100.0))));
            let pool = l.as_ref().is_some_and(|l| !l.plan.is_empty() && !self.rule.pool_plan.is_empty() && l.plan.starts_with(&self.rule.pool_plan));
            let order = if why.is_some() || excluded || !pool || basis != MEASURED { None } else {
                let resort = |e: &str| self.rule.last_resort(e);
                match (&onto, reading.as_ref().and_then(|r| r.resets_at)) {
                    (Ok(Some((home_email, _))), _) if *home_email != email && resort(home_email) && !resort(&email) => None,
                    (Ok(Some((home_email, _))), _) if *home_email != email && resort(&email) && !resort(home_email) => Some(format!(
                        "last resort: {email} is in switchrule.last_resort_homes and the fleet home's account {home_email} has room")),
                    (Ok(Some((home_email, home))), Some(own)) if *home_email != email && own > *home + ORDER_MARGIN_S => Some(format!(
                        "reset order: it resets {} and the fleet home's account {home_email} resets sooner ({}) with room", rule::short(Some(own)), rule::short(Some(*home)))),
                    _ => None,
                }
            };
            let mut reset = reading.as_ref().and_then(|r| r.resets_at);
            if refusal_why.is_some() && !self.dry {
                reset = self.remember_refused(&email, &got);
            }
            let gauge = reading.as_ref().map_or_else(|| format!("gauge unavailable ({})", err.clone().unwrap_or_default()),
                |r| format!("weekly_all {}% resets {} ({basis})", r.percent.map_or("None".into(), rule::g), rule::short(r.resets_at)));
            lines.push(format!("off home {label} on {email}: {gauge}{} -> {}{unknown}", if account_excluded { ", project-homed (excluded by owner), never moved" } else if excluded { ", homed by rehome (owner door), never moved" } else { "" },
                               match (&why, &order) {
                                   (Some(w), _) => format!("FIRE: {w}"),
                                   (None, Some(o)) => format!("MOVE: {o}"),
                                   (None, None) => refusal_note.clone().unwrap_or_else(|| "hold".into()),
                               }));
            let (why, turn_end) = match (why, order) {
                (Some(w), _) => (w, false),
                (None, Some(o)) => (o, true),
                (None, None) => continue,
            };
            let names: Vec<Option<String>> = if seats.is_empty() { vec![None] } else { seats.iter().cloned().map(Some).collect() };
            for seat in names {
                let subject = seat.clone().unwrap_or_else(|| dir.display().to_string());
                let key = self.rule.notice_key(seat.as_deref(), &email, &why, reset);
                let session = seat.as_deref().and_then(|s| self.record(s).ok().flatten()).and_then(|r| r["session"].as_str().map(str::to_owned));
                let seat_homed = seat.as_ref().and_then(|s| homed.get(s));
                let page = if let (false, Some(w)) = (account_excluded, seat_homed) {
                    Some(("homed by rehome (owner door)", format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and it is {w}. \
Nothing was switched: it needs a relaunch onto a home the fleet may use, or the owner's word.")))
                } else if excluded {
                    Some(("project-homed account", format!("fleet-autoswitch RED: {subject} runs on the project-homed account {email}, which is at its {why}. \
The owner's exclusion forbids moving it, so nothing was switched: it needs a relaunch onto a home the fleet may use, or the owner's word.")))
                } else if !pool {
                    lines.push(format!("off home {label} on {email}: not a switchable pool account, so it cannot be switched; nothing moved"));
                    continue;
                } else if seat.is_some() && session.as_deref().is_none_or(|s| Self::session_files(&alias, s, false).is_empty()) {
                    Some(("no transcript on the fleet home", format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and the fleet home \
does not hold its session {}'s transcript, so moving it would start a fresh conversation. Nothing was moved; it needs a seat move that carries the transcript.",
                        session.as_deref().unwrap_or("(none)"))))
                } else if let Err(cannot) = &onto {
                    Some(("the fleet home cannot take it", format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}, and the fleet home cannot \
take it this pass ({cannot}), so nothing was moved.")))
                } else if !mv {
                    Some(("autoswitch.off_home_move is off", format!("fleet-autoswitch RED: {subject} runs on its own home {}, whose account {email} is at its {why}. \
The move onto the fleet home is off (autoswitch.off_home_move), so nothing was switched.", dir.display())))
                } else {
                    None
                };
                if let Some((what, body)) = page {
                    if turn_end {
                        // Nothing is walled: a seat the reset order cannot move holds where it is, and no lead is paged.
                        lines.push(format!("off home {subject}: holds ({what}); nothing moved"));
                        continue;
                    }
                    if self.dry {
                        lines.push(format!("off home {label}: WOULD page its lead ({what})"));
                    } else if notified.contains_key(&key) {
                        lines.push(format!("off home {label}: paged already for this wall"));
                    } else {
                        lines.push(self.page_lead(seat.as_deref(), &body, &key));
                        notified.insert(key, json!(self.now));
                    }
                    continue;
                }
                if seat.as_ref().is_some_and(|s| self.get("off_home_pending").get(s.as_str()).is_some()) {
                    lines.push(format!("off home {subject}: its move is PENDING (above); nothing asked again"));
                    continue;
                }
                if self.dry {
                    lines.push(format!("off home {subject}: WOULD move it onto the fleet home {} and relaunch its session{}", alias.display(),
                                       if turn_end { " at its turn end" } else { "" }));
                    continue;
                }
                if !self.moves {
                    lines.push(format!("off home {subject}: WAITS: this pass's caller holds no autoswitch.run, so it moves no seat; nothing was written"));
                    let key = format!("{key}|no-grant");
                    if !turn_end && !notified.contains_key(&key) {
                        lines.push(self.page_lead(seat.as_deref(), &format!("fleet-autoswitch RED: {subject} runs on {email}, which is at its {why}; the move onto the fleet \
home waits on the timer's autoswitch.run grant, so it still burns that account."), &key));
                        notified.insert(key, json!(self.now));
                    }
                    continue;
                }
                // A reset-order move duty 2 refused (background work, a hold, no pane) is not asked again for ORDER_RETRY_S:
                // nothing is walled, and each ask writes the record and seeds the home's trust.
                let refused_at = seat.as_ref().and_then(|s| self.get("off_home_order_refused").get(s.as_str()).and_then(Value::as_f64));
                if turn_end && refused_at.is_some_and(|at| self.now - at < ORDER_RETRY_S) {
                    lines.push(format!("off home {subject}: its reset-order move was refused {}s ago; asked again after {}s", rule::g((self.now - refused_at.unwrap_or(self.now)).round()), rule::g(ORDER_RETRY_S)));
                    continue;
                }
                let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
                if seat.as_ref().is_some_and(|s| held.contains_key(s)) {
                    lines.push(format!("off home {subject}: a move whose stop is UNKNOWN is held across wall changes; read its liveness before any start"));
                    continue;
                }
                let (how, detail) = match &seat {
                    Some(s) => {
                        let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(s.as_str())).collect();
                        match live.as_slice() {
                            [p] if p.session.as_deref().is_some_and(|x| !x.is_empty()) =>
                                self.move_seat(s, p.session.as_deref().unwrap_or_default(), &dir, &alias,
                                    &if turn_end { format!("off-home {why} ({email})") } else { format!("off-home wall: {email} hit its {why}") }, turn_end),
                            [_] => (Moved::Refused, "its live process names no session; nothing was written".into()),
                            more => (Moved::Refused, format!("{} live processes name it, not exactly one; nothing was written", more.len())),
                        }
                    }
                    None => (Moved::Refused, "no seat names this process".into()),
                };
                if let (Moved::Unknown, Some(s)) = (&how, &seat) {
                    held.insert(s.clone(), json!(key));
                    self.set("off_home_unknown", Value::Object(held));
                }
                let ok = matches!(&how, Moved::Done(_));
                lines.push(format!("off home {subject}: {} ({detail})", match &how {
                    Moved::Done(_) => "moved onto the fleet home",
                    Moved::Kept => "move INCOMPLETE: its old process was stopped and the new one did not start",
                    Moved::Unknown => "move UNKNOWN: the new process did not start, and whether its old process ended did not read; nothing is started or retried",
                    Moved::Refused => "move REFUSED",
                }));
                if turn_end {
                    if let (Some(s), false) = (&seat, ok) {
                        if how == Moved::Refused {
                            let mut refused = self.get("off_home_order_refused").as_object().cloned().unwrap_or_default();
                            refused.insert(s.clone(), json!(self.now));
                            self.set("off_home_order_refused", Value::Object(refused));
                            continue;
                        }
                    }
                }
                lines.push(if let Moved::Done(session) = &how {
                    if let Some(s) = &seat {
                        let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
                        pending.insert(s.clone(), json!({"at": self.now, "session": session, "email": email, "why": why, "key": key,
                                                         "from": dir.display().to_string(), "turn_end": turn_end}));
                        self.set("off_home_pending", Value::Object(pending));
                    }
                    format!("off home {subject}: PENDING until its process is seen on the fleet home holding its session")
                } else {
                    self.page_lead(seat.as_deref(), &format!("fleet-autoswitch RED: {subject} ran on {email} at its {why}; {}", match how {
                        Moved::Kept => format!("its old process was stopped for the move onto the fleet home, and the new one did not start ({detail}); it needs a start on the fleet home."),
                        Moved::Unknown => format!("the move onto the fleet home did not start its new process, and whether its old process ended is UNKNOWN ({detail}). Nothing was started and the move is held across wall changes: read its liveness (`fleet seat where {subject}`) before any start."),
                        _ => format!("the move onto the fleet home failed ({detail}), so it still burns that account."),
                    }), &format!("{key}|move-refused"))
                });
                if ok {
                    self.set("off_home_last_switch", json!(self.now));
                    self.set("off_home_seat", json!(seat));
                    self.set("off_home_from", json!(email));
                }
            }
        }
        self.set("off_home_notified", Value::Object(notified));
        lines
    }

    fn pins(&mut self, alias: &Path, census: &Result<Vec<Proc>, String>, lines: &mut Vec<String>) -> BTreeSet<String> {
        let records = match self.pass_records() {
            Ok(r) => r,
            Err(e) => {
                lines.push(format!("off home: rehome pins UNKNOWN (the seat register is {e}); every off-home seat is read as unpinned"));
                return BTreeSet::new();
            }
        };
        let mut pinned = BTreeSet::new();
        for (seat, rec) in records.iter().filter(|(_, r)| r.get("error").is_none()) {
            let Some(pin) = rec.get(REHOME_PIN) else { continue };
            let Some(until) = pin.get("until").and_then(Value::as_f64) else {
                lines.push(format!("off home {seat}: its rehome pin does not read ({pin}); gauged as unpinned"));
                continue;
            };
            pinned.insert(seat.clone());
            if until > self.now {
                lines.push(format!("off home {seat}: pinned on {} until {} ({}); not counted off-home", rec["config_home"].as_str().unwrap_or("?"),
                                   rule::short(Some(until)), pin["because"].as_str().unwrap_or("no reason recorded")));
                continue;
            }
            let line = self.unpin(seat, alias, census);
            lines.push(line);
        }
        pinned
    }

    /// Move a seat whose rehome pin has expired back onto the fleet home. Every fact is read at the move, never from the
    /// pass's earlier read: the record is read again and its pin must still have expired (a renewed or cleared pin moves
    /// nothing). The fleet home must already hold its session's transcript, as the wall moves require, or nothing moves
    /// and its lead is paged once for this pin. A live seat is relaunched there at its turn end from the home its live
    /// process runs on (`move_seat` refuses when that home does not hold the transcript); a seat with no live process has
    /// its record pointed at the fleet home only when the fleet home's copy is at least as long as its pinned home's, since a
    /// plain start carries nothing. It shares the off-home move's bookkeeping: PENDING until proved (`prove_moves`), a
    /// refused one is not asked again for ORDER_RETRY_S, one whose stop is UNKNOWN is held.
    fn unpin(&mut self, seat: &str, alias: &Path, census: &Result<Vec<Proc>, String>) -> String {
        let rec = match self.record(seat) {
            Ok(Some(r)) if r.get("error").is_none() => r,
            Ok(_) => return format!("off home {seat}: its rehome pin expired, but its record no longer reads; nothing moved"),
            Err(e) => return format!("off home {seat}: its rehome pin expired, but the seat register did not read again ({e}); nothing moved"),
        };
        let Some(until) = rec[REHOME_PIN]["until"].as_f64() else {
            return format!("off home {seat}: its rehome pin was cleared since this pass read it; nothing moved");
        };
        let because = rec[REHOME_PIN]["because"].as_str().unwrap_or("no reason recorded").to_owned();
        if until > self.now {
            return format!("off home {seat}: its rehome pin was renewed to {} ({because}) since this pass read it; nothing moved", rule::short(Some(until)));
        }
        let why = format!("rehome pin expired {} ({because})", rule::short(Some(until)));
        let key = format!("{seat}|rehome-pin|{}", rule::g(until));
        if self.get("off_home_pending").get(seat).is_some() {
            return format!("off home {seat}: {why}; its move back is PENDING (above); nothing asked again");
        }
        let procs = match census {
            Ok(p) => p,
            Err(e) => return format!("off home {seat}: {why}; whether it runs is UNKNOWN (the census is {e}); nothing moved"),
        };
        let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(seat)).collect();
        // The session and the home it is read from: the live process's own, else the record's.
        let (session, from) = match live.as_slice() {
            [] => (rec["session"].as_str().unwrap_or_default().to_owned(), rec["config_home"].as_str().map(PathBuf::from)),
            [p] => (p.session.clone().unwrap_or_default(), p.home.as_deref().and_then(|h| real(Path::new(h))).or_else(|| p.home.as_deref().map(PathBuf::from))),
            more => return format!("off home {seat}: {why}; {} live processes name it, not exactly one; nothing moved", more.len()),
        };
        let Some(from) = from else { return format!("off home {seat}: {why}; it names no home to move from; nothing moved") };
        if from.as_path() == alias || real(&from).is_some_and(|f| Some(f) == real(alias)) {
            return self.clear_pin(seat, &rec, &why);
        }
        // THE DESTINATION: the fleet home holds its transcript, or a resume there starts a fresh conversation.
        if session.is_empty() || Self::session_files(alias, &session, false).is_empty() {
            let body = format!("fleet-autoswitch RED: {seat}'s rehome pin expired ({because}), and the fleet home does not hold its session {}'s \
transcript, so moving it would start a fresh conversation. Nothing was moved; it needs a seat move that carries the transcript.",
                               if session.is_empty() { "(none)" } else { &session });
            return self.page_once(seat, &body, &format!("{key}|no-transcript"), &why);
        }
        if self.dry {
            return format!("off home {seat}: {why} -> WOULD move it back onto the fleet home {}{}", alias.display(), if live.is_empty() { "" } else { " at its turn end" });
        }
        if !self.moves {
            return format!("off home {seat}: {why}; WAITS: this pass's caller holds no autoswitch.run, so it moves no seat; nothing was written");
        }
        if let Some(at) = self.get("off_home_order_refused").get(seat).and_then(Value::as_f64).filter(|at| self.now - at < ORDER_RETRY_S) {
            return format!("off home {seat}: {why}; its move back was refused {}s ago; asked again after {}s", rule::g((self.now - at).round()), rule::g(ORDER_RETRY_S));
        }
        let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
        if held.contains_key(seat) {
            return format!("off home {seat}: {why}; a move whose stop is UNKNOWN is held; read its liveness before any start");
        }
        if live.is_empty() {
            // No process: a plain start carries no transcript, so the fleet home's copy that a resume reads must hold the
            // pinned home's transcript byte for byte (the same bytes, or more after them); a length alone proves nothing.
            let source = session_at(&rec, &from, &session);
            let here = session_at(&rec, alias, &session);
            let proof = match (source.as_deref(), here.as_deref()) {
                (Some(s), Some(h)) => holds_prefix(h, s).map_err(|e| format!("did not read ({e})")),
                _ => Err("names no worktree to find it by".into()),
            };
            if !matches!(proof, Ok(true)) {
                let said = match proof { Ok(_) => "does not hold the bytes of the one on".to_owned(), Err(e) => format!("is unproved ({e}) against the one on") };
                let body = format!("fleet-autoswitch RED: {seat}'s rehome pin expired ({because}); it is not running, and the fleet home's transcript of \
its session {session} {said} its pinned home {}, so pointing it at the fleet home could resume another conversation. Nothing was moved; a \
relaunch carries the transcript.", from.display());
                return self.page_once(seat, &body, &format!("{key}|stale-transcript"), &why);
            }
            let mut moved = rec.clone();
            moved["config_home"] = json!(alias.display().to_string());
            if let Some(m) = moved.as_object_mut() {
                m.remove(REHOME_PIN);
                m.remove(fleetd_seats::rehome::HOMED_FIELD);
                m.remove("rehomed_from");
            }
            return match self.seams.put_record(seat, &rec, &moved) {
                Ok(()) => {
                    self.invalidate_pass_reads();
                    format!("off home {seat}: {why}; it is not running, so its record now starts it on the fleet home {} (its transcript there is final)", alias.display())
                }
                Err(e) => format!("off home {seat}: {why}; its record was not moved ({e})"),
            };
        }
        let (how, detail) = self.move_validated(seat, &rec, &session, &from, alias, &why, true);
        match how {
            Moved::Done(session) => {
                let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
                pending.insert(seat.to_owned(), json!({"at": self.now, "session": session, "email": "its pinned home", "why": why, "key": key,
                                                       "from": from.display().to_string(), "turn_end": true}));
                self.set("off_home_pending", Value::Object(pending));
                format!("off home {seat}: {why}; moving back onto the fleet home, PENDING until its process is seen there holding its session ({detail})")
            }
            Moved::Refused => {
                let mut refused = self.get("off_home_order_refused").as_object().cloned().unwrap_or_default();
                refused.insert(seat.to_owned(), json!(self.now));
                self.set("off_home_order_refused", Value::Object(refused));
                format!("off home {seat}: {why}; move back REFUSED ({detail})")
            }
            Moved::Unknown => {
                held.insert(seat.to_owned(), json!(key));
                self.set("off_home_unknown", Value::Object(held));
                let page = self.page_lead(Some(seat), &format!("fleet-autoswitch RED: {seat}'s rehome pin expired; the move back onto the fleet home did not start its new process, and whether its old process ended is UNKNOWN ({detail}). Read its liveness (`fleet seat where {seat}`) before any start."), &format!("{key}|unknown"));
                format!("off home {seat}: {why}; move back UNKNOWN ({detail}); {page}")
            }
            Moved::Kept => {
                let page = self.page_lead(Some(seat), &format!("fleet-autoswitch RED: {seat}'s rehome pin expired; its old process was stopped for the move back onto the fleet home, and the new one did not start ({detail}); it needs a start on the fleet home."), &format!("{key}|kept"));
                format!("off home {seat}: {why}; move back INCOMPLETE ({detail}); {page}")
            }
        }
    }

    /// An expired pin on a seat already on the fleet home: the pin is cleared, nothing else moves.
    fn clear_pin(&mut self, seat: &str, rec: &Value, why: &str) -> String {
        if self.dry || !self.moves {
            return format!("off home {seat}: {why}; it is already on the fleet home, so its pin {}", if self.dry { "WOULD be cleared" } else { "waits on autoswitch.run to be cleared" });
        }
        let mut cleared = rec.clone();
        if let Some(m) = cleared.as_object_mut() {
            m.remove(REHOME_PIN);
        }
        match self.seams.put_record(seat, rec, &cleared) {
            Ok(()) => {
                self.invalidate_pass_reads();
                format!("off home {seat}: {why}; it is already on the fleet home, so its pin was cleared")
            }
            Err(e) => format!("off home {seat}: {why}; it is already on the fleet home, and its pin was not cleared ({e})"),
        }
    }

    /// Page `seat`'s lead once for `key` (off_home_notified), a dry pass saying it would; the line names `why`.
    fn page_once(&mut self, seat: &str, body: &str, key: &str, why: &str) -> String {
        if self.dry {
            return format!("off home {seat}: {why}; WOULD page its lead (nothing moved)");
        }
        let mut notified = self.get("off_home_notified").as_object().cloned().unwrap_or_default();
        if notified.contains_key(key) {
            return format!("off home {seat}: {why}; paged already, nothing moved");
        }
        let page = self.page_lead(Some(seat), body, key);
        notified.insert(key.to_owned(), json!(self.now));
        self.set("off_home_notified", Value::Object(notified));
        format!("off home {seat}: {why}; nothing moved; {page}")
    }

    /// The subagents whose latest task notification in these transcripts is a failure on a limit refusal, and that do not run
    /// again (`helpers::ended`).
    fn walled_agents(&self, paths: &[PathBuf]) -> Vec<(String, Option<String>)> {
        helpers::ended(&self.s, self.now, paths, &|_, _| false).into_iter().map(|d| (d.id, d.name)).collect()
    }

    /// After the alias moved: every Claude seat pane on the fleet home showing the limit dialog with its cursor on
    /// option 1 gets ONE Enter (never a digit, an arrow or option 3), is read again, and once the dialog is gone is typed
    /// one `resume_line`. -> (lines, complete: every pane on the fleet home was read and answered or proved clear).
    ///
    /// A seat no process of which is running (the census) holds nothing once it is archived or its pane handle is
    /// dropped: no later pass could read that pane either, and a debt it owed ended with its process. So does one whose
    /// process the seat's own state reader proves gone too (`stopped`), when its pane reads blank, not at all, or as
    /// nobody's: with no process there is no dialog, and one raised after a wake is found by the later passes' look. A
    /// running seat whose pane does not read still holds it.
    ///
    /// THE ACCOUNT QUESTION COMES FIRST (`account_question`): it covers the pane until it is answered. `look` is the
    /// pass after the switch was recorded: only a running seat's pane is read, and only for that question. A seat
    /// passed over says why: a pane that did not read, a CLI's question that is not this one, and, while a kick follows
    /// the move (`autoswitch.account_question_follow_s`), who was read and showed none.
    fn dialogs(&mut self, old: &Path, accounts: Result<&[HostAccount], &String>, look: bool) -> (Vec<String>, bool) {
        let (Some(alias), target) = (self.alias(), self.alias_target()) else { return (vec![], true) };
        let (procs, census_gap) = match self.pass_census_with_gap() {
            Ok(p) => p,
            // A front with no seat doors has nothing to look at, on this pass or a later one.
            Err(e) if look && e == NOT_BOUND => return (vec![], true),
            Err(e) => return (vec![format!("limit dialogs UNKNOWN (the census is {e}): no pane was answered this pass")], false),
        };
        let on: Vec<PathBuf> = [Some(alias.clone()), real(&alias), target.clone()].into_iter().flatten().collect();
        let live: BTreeSet<String> = self.sessions_on(&procs, &on).into_values().flatten().collect();
        let records = match self.pass_records() {
            Ok(r) => r,
            Err(e) => return (vec![format!("limit dialogs UNKNOWN (the seat register is {e}): no pane was answered this pass")], false),
        };
        let (mut lines, mut complete, mut unbound) = (Vec::new(), true, Vec::<String>::new());
        let named: BTreeSet<String> = records.iter().map(|(s, _)| s.to_lowercase()).collect();
        let last_rows = self.num("autoswitch.dialog_last_rows").max(1.0) as usize;
        let auto = self.s.flag("autoswitch.dialog_auto_send");
        let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
        let on_stop = |screen: &str| rule::dialog_state(screen, last_rows) == "on-stop";
        let cleared = |screen: &str| !screen.trim().is_empty() && rule::dialog_state(screen, last_rows) == "none";
        // An Enter incurs debt until a clear read and a successful resume on that very pane and generation.
        let book = |key: &str| self.get(key).as_object().cloned().unwrap_or_default();
        let (pending_was, stuck_was, done_was, asked_was) = (book("dialog_pending"), book("dialog_stuck"), book("dialog_done"), book("account_question"));
        let by_now = |m: Map<String, Value>| -> Map<String, Value> { fleetd_seats::record::by_current_name(&self.root, m, |_| true).into_iter().collect() };
        let (mut pending, mut stuck, mut done) = (by_now(pending_was.clone()), by_now(stuck_was), by_now(done_was));
        let renamed = fleetd_seats::record::current_names(&self.root);
        for (former, owed) in &pending_was {
            let Some(now) = renamed.get(&former.to_lowercase()) else { continue };
            lines.push(if pending.get(now) == Some(owed) {
                format!("limit dialog {former}: renamed {now}; the dialog it owed is read under that name")
            } else {
                format!("limit dialog {former}: renamed {now}, which owes a dialog of its own; the former name's debt ends")
            });
        }
        // When the fleet home moved, as its link says; a pass that just moved it reads this moment.
        let moved = alias.symlink_metadata().ok().map(|m| m.mtime() as f64);
        let grace = self.num("autoswitch.refusal_window_s");
        let mut asked = by_now(asked_was);
        asked.retain(|seat, _| records.iter().any(|(s, _)| s == seat));
        let mut gone = Vec::<String>::new();
        // A seat with a debt that this pass reads nothing of, and why.
        let mut unread = BTreeMap::<String, &str>::new();
        let cli_questions = fleetd_seats::cliprompt::guarding(&CliQuestions(self.s.get(fleetd_seats::cliprompt::KEY)));
        let (mut quiet, mut idle) = (Vec::<String>::new(), Vec::<String>::new());
        for (seat, rec) in records {
            let native = rec["harness"].as_str().is_some_and(|h| h.starts_with(&self.s.text("seats.native_harness")));
            let skip = if !native {
                Some("not a native Claude seat")
            } else if rec.get("error").is_some() {
                Some("its record does not read")
            } else if rec["retired"] == true {
                Some("retired")
            } else if rec["archived"] == true {
                Some("archived")
            } else if !(live.contains(&seat) || rec["config_home"].as_str() == Some(&alias.display().to_string())) {
                Some("not on the fleet home")
            } else {
                None
            };
            if let Some(why) = skip {
                if pending.contains_key(&seat) {
                    unread.insert(seat, why);
                }
                continue;
            }
            let session = rec["session"].as_str().filter(|s| !s.is_empty());
            let running = procs.iter().any(|p| p.seat.as_ref() == Some(&seat) || (session.is_some() && p.session.as_deref() == session));
            // Absence from `procs` proves a seat stopped only on a complete local census, and never for a remote-node seat.
            let proven_not_running = !running && census_gap.is_none() && fleetd_seats::census::remote_node(&rec).is_none();
            if look && !running {
                idle.push(seat.clone());
                continue;
            }
            if !auto {
                unbound.push(seat.clone());
                continue;
            }
            // The archive is a file of its own (duty 2's .state/seat-archive), never a field of the record read here.
            if proven_not_running && matches!(fleetd_seats::record::archive_live(&self.root, &seat), Ok((Some(_), None))) {
                let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                gone.push(format!("{seat} (archived{})", if debt_cleared { ", debt cleared" } else { "" }));
                continue;
            }
            let debt = pending.get(&seat);
            if look && debt.is_none() && !asked.contains_key(&seat) {
                let could_be_walled = match (target.as_deref(), moved) {
                    (Some(home), Some(m)) => {
                        if census_gap.is_some() {
                            true
                        } else {
                            let main_procs: Vec<&Proc> = procs.iter()
                                .filter(|p| !p.child && !p.headless && (p.seat.as_ref() == Some(&seat) || (session.is_some() && p.session.as_deref() == session)))
                                .collect();
                            let any_unnamed = main_procs.iter().any(|p| p.session.as_deref().filter(|s| !s.is_empty()).is_none());
                            any_unnamed || main_procs.iter().filter_map(|p| p.session.as_deref().filter(|s| !s.is_empty())).chain(session).any(|s| {
                                self.walled_at(home, s).is_some_and(|(_, at)| {
                                    at < m + grace && done.get(&seat).and_then(|d| d["at"].as_f64()).is_none_or(|told| told < m || at < told)
                                })
                            })
                        }
                    }
                    _ => false,
                };
                if !could_be_walled {
                    if let Some(Ok(Some(screen))) = self.seams.pane_screen(&seat) {
                        if !screen.trim().is_empty()
                            && !self.asks_account(&screen)
                            && fleetd_seats::cliprompt::asking(&screen, &cli_questions).is_none()
                            && !self.screen_may_be_unknown(&screen, &cli_questions)
                            && rule::dialog_state(&screen, last_rows) == "none"
                        {
                            if !self.dry { fleetd_seats::accountpage::forget_told(&self.root, &seat); }
                            quiet.push(seat.clone());
                            continue;
                        }
                    }
                }
            }
            let read = self.seams.pane(&seat);
            let nobodys = match &read {
                Ok(Some(pane)) => pane.screen.trim().is_empty() || !pane.binding.as_ref().is_some_and(DialogBinding::known),
                Ok(None) => debt.is_some(),
                Err(e) => e != NOT_BOUND && !e.contains(PANE_GONE),
            };
            if let Some(state) = (proven_not_running && nobodys).then(|| self.seams.stopped(&seat).ok().flatten()).flatten() {
                let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                gone.push(format!("{seat} ({state}, no process{})", if debt_cleared { ", debt cleared" } else { "" }));
                continue;
            }
            self.copy_went_through(&seat, &read, &mut asked, &mut lines);
            self.helpers_follow(&seat, &rec, read.as_ref().ok().and_then(Option::as_ref).and_then(|p| p.binding.as_ref()), &mut asked, &mut lines);
            self.name_copy(&seat, &read, &mut asked, &mut lines);
            let pane = match read {
                Ok(Some(pane)) => pane,
                Ok(None) => {
                    if debt.is_some() {
                        lines.push(format!("limit dialog {seat}: no pane read can prove the owed dialog clear"));
                    }
                    continue;
                }
                // No pane read is bound on this front at all: no later pass could read or answer this dialog either, so it
                // is one UNKNOWN line for the pass, not a reason to hold the switch unrecorded forever.
                Err(e) if e == NOT_BOUND => {
                    unbound.push(seat.clone());
                    continue;
                }
                Err(e) if proven_not_running && e.contains(PANE_GONE) => {
                    let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                    gone.push(format!("{seat} (dropped pane{})", if debt_cleared { ", debt cleared" } else { "" }));
                    continue;
                }
                Err(e) if look => {
                    lines.push(format!("account question {seat}: its pane did not read ({e}), so whether it asks is UNKNOWN; the next look reads it again"));
                    continue;
                }
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: its pane did not read ({e})"));
                    complete = false;
                    continue;
                }
            };
            if pane.screen.trim().is_empty() {
                lines.push(format!("limit dialog {seat}: a blank pane does not prove it clear; pressed and typed nothing"));
                complete = false;
                continue;
            }
            let pane = self.owner_proven(&seat, pane, &mut lines);
            let (pane, copied) = if self.asks_account(&pane.screen) {
                match self.account_question(&seat, &rec, &pane, accounts, &mut asked, &mut lines) {
                    Some(after) => (after, true),
                    None => {
                        complete = false;
                        continue;
                    }
                }
            } else {
                match fleetd_seats::cliprompt::asking(&pane.screen, &cli_questions) {
                    Some(prompt) if !self.pages().is_own_prompt(&prompt.text) => {
                        self.forget_unknown(&seat, &mut asked);
                        lines.push(format!("account question {seat}: its screen asks {:?}, which does not read as the account question; pressed nothing", prompt.text));
                    }
                    _ if self.unknown_page(
                        &account_question::UnknownPageSeat { seat: &seat, rec: &rec, home: target.as_deref() },
                        &pane, &cli_questions, &mut asked, &mut lines,
                    ) => {
                        complete = false;
                        continue;
                    }
                    Some(prompt) => lines.push(format!("account question {seat}: its screen asks {:?}, which does not read as the account question; pressed nothing", prompt.text)),
                    None => {
                        if !self.dry { fleetd_seats::accountpage::forget_told(&self.root, &seat); }
                        quiet.push(seat.clone());
                    }
                }
                (pane, false)
            };
            // THE WALL THE MOVE ENDED: the refusal this seat stands at came from the account it left. One after fleet's own line
            // for this move is the new account's, and so is one long after the move.
            let walled = target.as_ref().zip(pane.binding.as_ref()).and_then(|(home, b)| self.walled_at(home, &b.session)).filter(|(_, at)| {
                moved.is_some_and(|m| *at < m + grace && done.get(&seat).and_then(|d| d["at"].as_f64()).is_none_or(|told| told < m || *at < told))
            });
            if look && !copied && walled.is_none() {
                continue;
            }
            // A stuck answer to an earlier refusal says nothing of this one.
            if let (Some((_, at)), Some(old)) = (&walled, stuck.get(&seat).and_then(|s| s["at"].as_f64())) {
                if old < *at {
                    pending.remove(&seat);
                    stuck.remove(&seat);
                }
            }
            if copied {
                // What the conversation before the copy owed ended with it.
                pending.remove(&seat);
                stuck.remove(&seat);
            }
            let unproven = pane.unproven();
            let Some(binding) = pane.binding.filter(DialogBinding::known) else {
                lines.push(format!("limit dialog {seat}: {unproven}; pressed and typed nothing"));
                complete = false;
                continue;
            };
            let bound = json!(binding);
            if let Some(owed) = pending.get(&seat).filter(|owed| owed["generation"].as_str().is_some_and(|g| !g.trim().is_empty() && g != binding.generation)).cloned() {
                pending.remove(&seat);
                stuck.remove(&seat);
                let said = |k: &str| owed[k].as_str().unwrap_or("?").to_owned();
                lines.push(format!("limit dialog {seat}: the dialog it owed was on conversation generation {} (pane {}), and its pane now holds \
generation {}: that debt ended with its generation", said("generation"), said("pane"), binding.generation));
            }
            let debt = pending.get(&seat);
            let (refusal, refused_at) = walled.map_or((String::new(), None), |(id, at)| (id, Some(at)));
            let answered = done.get(&seat).is_some_and(|d| ["pane", "generation", "session"].iter().all(|k| d[*k] == json!(binding)[*k])
                && refused_at.is_none_or(|at| d["at"].as_f64().is_some_and(|told| at < told)));
            let mut dialog = rule::dialog_state(&pane.screen, last_rows);
            if dialog == "elsewhere" && debt.is_none() && !answered && !self.dry && matches!(self.seams.held(&seat), Ok(None)) {
                dialog = self.cursor_to_stop(&seat, &binding, &refusal, &pane.screen, last_rows, settle, &mut lines);
            }
            if dialog == "none" && debt.is_none() && (refused_at.is_none() || answered) {
                continue;
            }
            if dialog == "elsewhere" {
                lines.push(format!("limit dialog {seat}: showing, but its cursor is not proven on option 1; pressed nothing"));
                complete = false;
                continue;
            }
            if debt.is_some_and(|owed| *owed != bound) {
                lines.push(format!("limit dialog {seat}: this pane and conversation generation do not prove the owed dialog; pressed and typed nothing"));
                continue;
            }
            // A stuck generation is sent nothing more. Read clear on the same generation, it was answered by hand.
            if let Some(why) = stuck.get(&seat).filter(|s| s["binding"] == bound).map(|s| s["why"].as_str().unwrap_or("stuck").to_owned()) {
                if dialog == "none" {
                    pending.remove(&seat);
                    stuck.remove(&seat);
                    lines.push(format!("limit dialog {seat}: read clear after its stuck attempt ({why}); nothing more was typed into this generation"));
                } else {
                    lines.push(format!("limit dialog {seat}: stuck ({why}); nothing more is sent to this conversation generation"));
                    complete = false;
                }
                continue;
            }
            let resume = || {
                let mut paths: Vec<PathBuf> = [Some(old.to_path_buf()), target.clone()].into_iter().flatten()
                    .flat_map(|h| Self::session_files(&h, &binding.session, false)).collect();
                paths.dedup();
                let agents = self.walled_agents(&paths);
                (rule::resume_line(&agents, None), agents.into_iter().map(|(id, _)| id).collect::<Vec<_>>())
            };
            let hold = || match self.seams.held(&seat) {
                Ok(None) => None,
                Ok(Some(why)) => Some(format!("the seat is held ({why})")),
                Err(e) => Some(format!("its hold did not read ({e})")),
            };
            // Stuck: the debt stays, nothing more is sent to this generation, and the seat's lead is told once.
            let mut stick = |kind: &str, why: String, lines: &mut Vec<String>, pending: &mut Map<String, Value>| {
                pending.insert(seat.clone(), bound.clone());
                stuck.insert(seat.clone(), json!({"binding": bound, "why": why, "kind": kind, "at": self.now}));
                let body = format!("fleet-autoswitch: limit dialog {seat} is stuck: {why}. Nothing more is sent to its conversation \
generation ({}); answer its dialog by hand and tell it to continue.", binding.generation);
                let key = format!("autoswitch/dialog-stuck/{seat}/{}", fleetd_infra::crypto::sha256_hex(binding.generation.as_bytes()).get(..16).unwrap_or_default());
                let told = self.page_lead(Some(&seat), &body, &key);
                lines.push(format!("limit dialog {seat}: STUCK, {why}; nothing more is sent to this generation; {told}"));
            };
            let present = |why: &str| {
                let body = format!("fleet-autoswitch: limit dialog {seat} was not answered: a person is at its pane ({why}). Nothing was \
typed; a later pass answers it once the pane is left alone, or answer it by hand.");
                let key = format!("autoswitch/dialog-present/{seat}/{}", fleetd_infra::crypto::sha256_hex(binding.generation.as_bytes()).get(..16).unwrap_or_default());
                self.page_lead(Some(&seat), &body, &key)
            };
            let went_on = || target.as_ref().is_some_and(|home| self.went_on(home, &binding.session));
            if dialog == "none" && debt.is_some() && !self.dry && went_on() {
                pending.remove(&seat);
                lines.push(format!("limit dialog {seat}: read clear, and its transcript shows it went on; typed nothing"));
                continue;
            }
            let proof = if dialog == "none" {
                if self.dry {
                    if debt.is_none() { lines.push(format!("limit dialog {seat}: stopped at a limit refusal with no dialog; WOULD type: {}", resume().0)); }
                    continue;
                }
                if debt.is_some() { "read clear after an earlier pass's Enter" } else { NO_DIALOG }
            } else {
                if debt.is_some() {
                    lines.push(format!("limit dialog {seat}: waiting for the same dialog to clear after Enter; did not press it again"));
                    continue;
                }
                if self.dry {
                    lines.push(format!("limit dialog {seat}: WOULD press Enter on option 1 and type: {}", resume().0));
                    continue;
                }
                if answered {
                    stick("second-dialog", "a second limit dialog in a conversation generation already answered".into(), &mut lines, &mut pending);
                    complete = false;
                    continue;
                }
                if let Some(why) = hold() {
                    lines.push(format!("limit dialog {seat}: {why}; pressed nothing"));
                    complete = false;
                    continue;
                }
                let sent = match self.seams.enter(&seat, &binding, &refusal, &on_stop) {
                    Ok(sent) => {
                        self.invalidate_pass_reads();
                        sent
                    }
                    Err(e) if e.contains(DIALOG_SPENT) => {
                        stick("second-dialog", format!("its Enter was already spent on this generation ({e})"), &mut lines, &mut pending);
                        complete = false;
                        continue;
                    }
                    Err(e) if e.contains(DIALOG_PRESENT) => {
                        let told = present(&e);
                        lines.push(format!("limit dialog {seat}: Enter on option 1 was not sent: a person is at the pane ({e}); {told}"));
                        complete = false;
                        continue;
                    }
                    Err(e) => {
                        lines.push(format!("limit dialog {seat}: Enter on option 1 was not sent ({e})"));
                        complete = false;
                        continue;
                    }
                };
                pending.insert(seat.clone(), bound.clone());
                if !sent.confirmed {
                    lines.push(format!("limit dialog {seat}: Enter on option 1 UNKNOWN ({})", sent.window));
                    stick("unconfirmed", format!("the host did not confirm the Enter ({})", sent.why.as_deref().unwrap_or("no reason given")), &mut lines, &mut pending);
                    continue;
                }
                lines.push(format!("limit dialog {seat}: Enter on option 1 sent ({})", sent.window));
                std::thread::sleep(settle);
                if !matches!(self.seams.pane(&seat), Ok(Some(pane)) if pane.binding.as_ref() == Some(&binding) && cleared(&pane.screen)) {
                    stick("reread-failed", "Enter on option 1 sent, but no read proved the same dialog clear; typed nothing, the move stays unrecorded".into(), &mut lines, &mut pending);
                    continue;
                }
                "option 1 taken"
            };
            // A hold can arrive during settle or between passes. Only the line is still owed.
            if let Some(why) = hold() {
                lines.push(format!("limit dialog {seat}: {proof}; {why}; typed nothing"));
                continue;
            }
            let (line, named) = resume();
            // With no dialog to prove the turn ended, the transcript does, read again at the fence's last look: a message that
            // came since the first look started a turn of its own, and nothing is typed into that. Nor after a dialog.
            let standing = |screen: &str| cleared(screen) && if proof == NO_DIALOG {
                target.as_ref().and_then(|home| self.walled_at(home, &binding.session)).is_some_and(|(id, _)| id == refusal)
            } else {
                !went_on()
            };
            let sent = match self.seams.type_line(&seat, &binding, &refusal, &line, &standing) {
                Ok(sent) => {
                    self.invalidate_pass_reads();
                    sent
                }
                Err(e) if e.contains(DIALOG_SPENT) => {
                    stick("second-dialog", format!("{proof}; its line was already spent on this generation ({e})"), &mut lines, &mut pending);
                    continue;
                }
                Err(e) if e.contains(DIALOG_PRESENT) => {
                    let told = present(&e);
                    lines.push(format!("limit dialog {seat}: {proof}; the line was not typed: a person is at the pane ({e}); {told}"));
                    continue;
                }
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: {proof}; the line was not typed ({e})"));
                    continue;
                }
            };
            if !sent.confirmed {
                lines.push(format!("limit dialog {seat}: {proof}; the line UNKNOWN ({})", sent.window));
                stick("unconfirmed", format!("the host did not confirm the line ({})", sent.why.as_deref().unwrap_or("no reason given")), &mut lines, &mut pending);
                continue;
            }
            lines.push(format!("limit dialog {seat}: {proof}; the line sent ({})", sent.window));
            std::thread::sleep(settle);
            let after = self.seams.pane(&seat).ok().flatten().filter(|p| p.binding.as_ref() == Some(&binding));
            // The line is this conversation's first message on the new account: the account question it raises is the line
            // delivered, and the question holds the switch until it is answered.
            let asks = after.as_ref().is_some_and(|p| self.asks_account(&p.screen));
            if !asks && after.is_none_or(|p| fleetd_seats::host::holds_line(&p.screen, &line) != Some(false)) {
                stick("reread-failed", "the line was sent, but no read proved it left the input box".into(), &mut lines, &mut pending);
                continue;
            }
            pending.remove(&seat);
            let mut told = bound;
            told["at"] = json!(self.now);
            done.insert(seat.clone(), told);
            // The line named them: no row says it again.
            if let Err(e) = helpers::record(&self.root, &self.s, &seat, &named, Some(self.now), self.now) {
                lines.push(format!("helpers {seat}: named in its line, but that did not record ({e})"));
            }
            lines.push(format!("limit dialog {seat}: {proof}; told to continue and resume its subagents"));
            if asks {
                lines.push(format!("account question {seat}: raised by that line; the next pass reads it"));
                complete = false;
            }
        }
        if moved.is_some_and(|m| self.now - m < self.num("autoswitch.account_question_follow_s")) && !(quiet.is_empty() && idle.is_empty()) {
            let names = |seats: &[String]| if seats.is_empty() { "none".to_owned() } else { seats.join(", ") };
            lines.push(format!("account question: read and not shown by {}; not running, so not read: {}", names(&quiet), names(&idle)));
        }
        if !gone.is_empty() {
            lines.push(format!("limit dialogs: {} seat(s) not running, archived or with a dropped pane, hold nothing ({})", gone.len(), gone.join(", ")));
        }
        // No record names it, under any name, and a whole census shows no process under that name or the debt's session.
        let unheld = |seat: &str, owed: Option<&Value>| census_gap.is_none() && !procs.iter().any(|p| {
            p.seat.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(seat))
                || owed.and_then(|o| o["session"].as_str()).is_some_and(|s| !s.is_empty() && p.session.as_deref() == Some(s))
        });
        let (mut orphans, mut kept) = (Vec::<String>::new(), Vec::<String>::new());
        for seat in pending.keys().chain(stuck.keys()).filter(|s| !named.contains(&s.to_lowercase())).cloned().collect::<BTreeSet<_>>() {
            if unheld(&seat, pending.get(&seat)) {
                orphans.push(seat);
            } else if pending.contains_key(&seat) {
                kept.push(seat);
            }
        }
        if !orphans.is_empty() {
            for seat in &orphans {
                pending.remove(seat);
                stuck.remove(seat);
            }
            lines.push(format!("limit dialogs: {} debt(s) whose seat no record names, under any name, and no process runs as, hold nothing and end ({})",
                orphans.len(), orphans.join(", ")));
        }
        // A held debt is said once per change of (debt, reason), and again only when either changes or the debt ends and comes
        // back: a pass runs every few seconds, and a line per pass floods the log its reader reads. The last said pair per seat
        // is kept in the pass's own state (`dialog_held_said`); a seat no longer held leaves it.
        if !look {
            let kept_why = if census_gap.is_some() { "the census is incomplete" } else { "a process still runs under that name or session" };
            let held = kept.iter().map(|seat| (seat, format!("no record names it, under any name, but {kept_why}")))
                .chain(unread.iter().map(|(seat, why)| (seat, format!("this pass reads nothing of it ({why})"))))
                .filter(|(seat, _)| pending.contains_key(*seat));
            let was = self.get(HELD_SAID).as_object().cloned().unwrap_or_default();
            let mut said = Map::new();
            for (seat, why) in held {
                let owed = &pending[seat];
                let key = format!("{owed}|{why}");
                if was.get(seat).and_then(Value::as_str) != Some(key.as_str()) {
                    lines.push(format!("limit dialog {seat}: owes the dialog of conversation generation {} (pane {}), and {why}; \
that debt holds the switch unrecorded (said once until it or its reason changes)", owed["generation"].as_str().unwrap_or("?"), owed["pane"].as_str().unwrap_or("?")));
                }
                said.insert(seat.clone(), Value::String(key));
            }
            if said != was {
                self.set(HELD_SAID, Value::Object(said));
            }
        }
        if !unbound.is_empty() && !look {
            let why = if auto { "no pane read is bound on this front" } else { "autoswitch.dialog_auto_send is off" };
            lines.push(format!("limit dialogs UNKNOWN for {} seat(s) on the fleet home ({}): {why}, so none was read or answered; \
a seat showing the limit dialog needs Enter on option 1 by hand", unbound.len(), unbound.join(", ")));
        }
        complete &= pending.is_empty();
        self.set("dialog_pending", Value::Object(pending));
        self.set("dialog_stuck", Value::Object(stuck));
        self.set("dialog_done", Value::Object(done));
        self.set("account_question", Value::Object(asked));
        (lines, complete)
    }

    /// The limit dialog with its cursor below option 1: one Up at a time, each on a page read to show that very row, until
    /// option 1 is proven selected. Option 3 spends credits, so no Enter ever goes from here. -> the dialog state read last.
    #[allow(clippy::too_many_arguments)]
    fn cursor_to_stop(&self, seat: &str, binding: &DialogBinding, refusal: &str, screen: &str, last_rows: usize, settle: std::time::Duration,
                      lines: &mut Vec<String>) -> &'static str {
        let mut at = rule::dialog_cursor(screen, last_rows);
        while let Some(row) = at.filter(|row| *row > 1) {
            let sent = self.seams.account_key(seat, binding, DialogKey::Up, &format!("limit/{refusal}/up/{row}"), &|s| rule::dialog_cursor(s, last_rows) == Some(row));
            match sent {
                Ok(sent) => lines.push(format!("limit dialog {seat}: Up from option {row} {} ({})", if sent.confirmed { "sent" } else { "UNKNOWN" }, sent.window)),
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: Up from option {row} was not sent ({e})"));
                    return "elsewhere";
                }
            }
            std::thread::sleep(settle);
            let read = self.seams.pane(seat).ok().flatten().filter(|p| p.binding.as_ref() == Some(binding));
            at = read.as_ref().and_then(|p| rule::dialog_cursor(&p.screen, last_rows)).filter(|now| *now == row - 1);
        }
        if at == Some(1) { "on-stop" } else { "elsewhere" }
    }

    /// After the alias moved: its walled seats' dialogs answered FIRST, and only then the move recorded (`fleet_target`):
    /// a pass that could not read or answer a pane leaves the move unrecorded, so the next pass answers it again.
    fn after_move(&mut self, old: &Path, now_on: &Path, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        let (lines, complete) = self.dialogs(old, accounts, false);
        if complete {
            self.set("fleet_target", json!(now_on.display().to_string()));
            self.end_streak();
        }
        lines
    }

    /// A switch that stays unrecorded pass after pass is told, never only logged: at
    /// `autoswitch.unrecorded_page_passes` passes running, the lead of a seat whose debt holds it is paged once, with
    /// what this pass said of its dialogs; the streak's count is kept in the state file (`unrecorded_streak`) and ends
    /// when the switch is recorded or the fleet home moves again. 0 never pages.
    fn unrecorded_streak(&mut self, held: &Path, now_on: &Path, why: &[String]) -> Vec<String> {
        let at = now_on.display().to_string();
        let was = self.get(STREAK).clone();
        let same = was["target"].as_str() == Some(at.as_str());
        let passes = if same { was["passes"].as_u64().unwrap_or(0) + 1 } else { 1 };
        let since = if same { was["since"].as_f64().unwrap_or(self.now) } else { self.now };
        let mut paged = same && was["paged"] == true;
        let bar = self.num("autoswitch.unrecorded_page_passes").max(0.0) as u64;
        let mut out = Vec::new();
        if bar > 0 && passes >= bar && !paged && !self.dry {
            let holder = self.get("dialog_pending").as_object().and_then(|m| m.keys().next().cloned());
            let body = format!("fleet-autoswitch: the fleet home moved to {at}, and {passes} passes running have left the switch unrecorded \
(fleet_target still names {}) since {}: {}. Answer or clear what holds it; autoswitch.json's dialog_pending names each seat's owed dialog.",
                held.display(), crate::clock::utc_stamp(since), if why.is_empty() { "no pass said why".to_owned() } else { why.join("; ") });
            let key = format!("autoswitch/unrecorded/{}", fleetd_infra::crypto::sha256_hex(format!("{at}@{since}").as_bytes()).get(..16).unwrap_or_default());
            let told = self.page_lead(holder.as_deref(), &body, &key);
            out.push(format!("unrecorded for {passes} passes running (autoswitch.unrecorded_page_passes {bar}): {told}"));
            if told.starts_with("page: ") || told.ends_with("posted") {
                paged = true;
            }
        }
        self.set(STREAK, json!({"target": at, "passes": passes, "since": since, "paged": paged}));
        out
    }

    /// A recorded switch ends the unrecorded streak.
    fn end_streak(&mut self) {
        if !self.get(STREAK).is_null() {
            self.set(STREAK, Value::Null);
        }
    }

    /// The switch is recorded, and Claude Code asks its account question only at a seat's next message: each pass within
    /// `autoswitch.account_question_look_s` of the fleet home's move still looks for it on the running seats, and for a seat
    /// the account it left refused as the home moved.
    fn look_for_questions(&mut self, now_on: &Path, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        let moved = self.alias().and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64);
        if moved.is_none_or(|at| self.now - at >= self.num("autoswitch.account_question_look_s")) {
            return vec![];
        }
        self.dialogs(now_on, accounts, true).0
    }

    /// The move's own step, as a kick's look takes it between passes: its dialogs while the switch is unrecorded (which record
    /// it once they are answered), the account question once it is recorded. No streak is counted: that is the passes'.
    fn move_step(&mut self) -> Vec<String> {
        let Some(now_on) = self.alias_target() else { return vec![] };
        match self.get("fleet_target").as_str().map(PathBuf::from) {
            Some(held) if held != now_on => {
                let accounts = self.seams.host_accounts();
                self.after_move(&held, &now_on, accounts.as_deref())
            }
            Some(_) => {
                let moved = self.alias().and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64);
                if moved.is_none_or(|at| self.now - at >= self.num("autoswitch.account_question_look_s")) {
                    return vec![];
                }
                let accounts = self.seams.host_accounts();
                self.dialogs(&now_on, accounts.as_deref(), true).0
            }
            None => vec![],
        }
    }

    // -- the pass ----------------------------------------------------------------------------------------------------
    pub fn claude(&mut self, threshold: Option<f64>, assume: Option<f64>) -> Vec<String> {
        // Check the spares even on a hold or unreadable gauge. Share one host list with the switch,
        // and keep delivery after the decision so an alarm cannot delay a needed switch.
        let accounts = self.seams.host_accounts();
        let mut lines = self.claude_switch(threshold, assume, accounts.as_deref());
        lines.extend(self.unread_exclusions());
        match accounts {
            Ok(rows) => self.chain_life(&rows, &mut lines),
            Err(_) => lines.push("chain life UNKNOWN: the pane host account list did not read".into()),
        }
        lines
    }

    fn claude_switch(&mut self, threshold: Option<f64>, assume: Option<f64>, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        let mut lines = Vec::new();
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let (Some(alias), Some(now_on)) = (self.alias(), self.alias_target()) else {
            let why = "no fleet Claude account resolved";
            lines.push(format!("{why}: the alias {} names no account", self.alias().map_or("?".into(), |a| a.display().to_string())));
            lines.extend(self.off_home(threshold, Err(why.into())));
            if self.alias().is_some_and(|a| a.symlink_metadata().is_ok()) && assume.is_none() {
                rehearse::note_reading(self, "claude", Err(why));
                if rehearse::should_rehearse(self, "claude") {
                    let rlines = vec![format!("rehearsal claude: would not move fleet-claude-home from ?: {why} (no move)")];
                    rehearse::record_rehearsal(self, "claude", &rlines);
                    lines.extend(rlines);
                }
            }
            return lines;
        };
        let Some(account) = email_of(&now_on, max) else {
            let why = "no fleet Claude account resolved";
            lines.push(format!("{why}: the alias {} names no account", alias.display()));
            lines.extend(self.off_home(threshold, Err(why.into())));
            if assume.is_none() {
                rehearse::note_reading(self, "claude", Err(why));
                if rehearse::should_rehearse(self, "claude") {
                    let rlines = vec![format!("rehearsal claude: would not move fleet-claude-home from ?: {why} (no move)")];
                    rehearse::record_rehearsal(self, "claude", &rlines);
                    lines.extend(rlines);
                }
            }
            return lines;
        };
        match self.get("fleet_target").as_str().map(PathBuf::from) {
            Some(held) if held != now_on => {
                // TWO READERS OF ONE FACT: the alias (what the host selected and every seat burns) and `fleet_target` (the switch
                // this file has recorded). They disagree from a switch until its walled seats' dialogs are answered; the pass says
                // so every time, never silently.
                let said = |p: &Path| email_of(p, max).unwrap_or_else(|| "no account".into());
                let (was, is) = (said(&held), said(&now_on));
                let why = self.after_move(&held, &now_on, accounts);
                let recorded = self.get("fleet_target").as_str() == Some(now_on.display().to_string().as_str());
                lines.extend(why.iter().cloned());
                lines.push(format!("fleet_target {} ({was}) disagreed with the fleet home's account {} ({is}): {}", held.display(), now_on.display(),
                                   if recorded { "the switch is recorded now" } else { "the switch stays unrecorded until its limit dialogs are answered; the next pass tries again" }));
                if recorded {
                    self.end_streak();
                } else {
                    lines.extend(self.unrecorded_streak(&held, &now_on, &why));
                }
            }
            Some(_) => {
                self.end_streak();
                lines.extend(self.look_for_questions(&now_on, accounts));
            }
            None => self.set("fleet_target", json!(now_on.display().to_string())),
        }
        let live = login(&now_on, self.now, self.num("autoswitch.token_margin_s"), max).is_some_and(|l| l.live);
        let (mut reading, mut err) = match if live { self.usage(&account).0 } else { Err("no live access token".into()) } {
            Ok(r) => (Some(r), None),
            Err(e) => (None, Some(e)),
        };
        if let Some(p) = assume {
            reading = Some(Reading { percent: Some(p), ..reading.unwrap_or_default() });
            err = None;
        } else {
            match (&reading, err.as_deref()) {
                (Some(_), _) => rehearse::note_reading(self, "claude", Ok(())),
                (None, Some(e)) => rehearse::note_reading(self, "claude", Err(e)),
                (None, None) => {}
            }
        }
        let (mut why, mut hard_read) = (None, None);
        if let Some(r) = &reading {
            if assume.is_none() {
                self.remember(&account, r);
            }
            why = self.rule.wall(r, threshold.map(|t| t * 100.0));
            hard_read = self.rule.hard(r);
        }
        // THE REFUSALS: the vendor's own answer to the seats outranks any reading and makes a soft wall hard.
        let (mut refused, mut under) = (None, None);
        let window = self.num("autoswitch.refusal_window_s");
        if hard_read.is_none() && window > 0.0 && !self.s.words("autoswitch.refusal_words").is_empty() {
            let moved = alias.symlink_metadata().ok().map(|m| m.mtime() as f64);
            let floor = (self.now - window).max(moved.unwrap_or_default());
            match self.pass_census() {
                Ok(procs) => {
                    let sessions = self.sessions_on(&procs, &[alias.clone(), now_on.clone()]);
                    let new = self.session_refusals(&now_on, &sessions, floor, &mut Vec::new());
                    let got = self.cached(&self.account_of_home(&now_on), new, floor);
                    (refused, under) = self.refusal_wall(&got, "on the fleet home");
                    if refused.is_some() && !self.dry {
                        self.remember_refused(&account, &got);
                    }
                }
                Err(e) => under = Some(format!("refusals UNKNOWN (the census is {e}): the gauge alone answers this pass")),
            }
        }
        // JUST BEFORE THE WALL (`near_wall`): the use computed between two whole percents, softer than either reason above.
        let near = if assume.is_none() { self.near_wall(&account, threshold.map_or(self.rule.week_wall, |t| t * 100.0)) } else { near_wall::Near::default() };
        let computed = near.fire.filter(|_| why.is_none() && refused.is_none());
        // THE FLEET HOME'S OWN LOGIN ENDS (`login_end`): a reason to leave it beside the walls, never a hard one.
        let mut ending = Vec::new();
        let mut leaving = self.leaving(&now_on, &account, &mut ending);
        if let Some(l) = &mut leaving { l.alone = why.is_none() && refused.is_none() && computed.is_none(); }
        let only_computed = computed.is_some() && leaving.is_none();
        let fire = [why.clone(), refused.clone(), computed, leaving.as_ref().map(|l| l.why.clone())].into_iter().flatten().collect::<Vec<_>>().join("; ");
        let tail = if fire.is_empty() { "hold".to_owned() } else { format!("FIRE: {fire}") };
        lines.push(match &reading {
            None => format!("gauge unavailable for {account} ({}){}", err.as_deref().unwrap_or_default(), if fire.is_empty() { ": retry next pass".into() } else { format!(" -> {tail}") }),
            Some(r) => format!("gauge {account}: weekly_all {}% resets {}, session {}% -> {tail}", r.percent.map_or("None".into(), rule::g),
                               rule::short(r.resets_at), r.session_percent.map_or("None".into(), rule::g)),
        });
        lines.extend(near.said);
        let refusing = under.is_some();
        lines.extend(under);
        if leaving.is_none() && self.login_ends(&now_on).is_ok() { self.rearm_login_end(); }
        lines.extend(ending);
        // The fleet home takes a moved seat only when its own gauge read and it holds (no wall, no refusal).
        let onto = match (&reading, fire.is_empty()) {
            (Some(r), true) => Ok(r.resets_at.map(|at| (account.clone(), at))),
            (None, _) => Err(format!("its own gauge for {account} did not read")),
            (Some(_), false) if leaving.as_ref().is_some_and(|l| l.alone) => Err(format!("{account} is being left ({fire})")),
            (Some(_), false) => Err(format!("{account} is at its own wall ({fire})")),
        };
        lines.extend(self.off_home(threshold, onto));
        if assume.is_none() && rehearse::should_rehearse(self, "claude") {
            let rlines = rehearse::claude(self, &alias, &now_on, &account, reading.as_ref(), err.as_deref(), accounts);
            rehearse::record_rehearsal(self, "claude", &rlines);
            lines.extend(rlines);
        }
        if fire.is_empty() {
            // An unavailable gauge can also leave `fire` empty; that is not evidence of recovery.
            if reading.is_some() { self.clear_headroom_page(); }
            // Room read and no refusal standing against it: the helpers an ended wall left dead are named to their parents.
            if reading.is_some() && !refusing { lines.extend(helpers::tell(self, None)); }
            return lines;
        }
        if near.close { self.near_wall_tried(); }
        let hard = refused.is_some() || hard_read.is_some();
        let accounts = match accounts {
            Ok(a) => a,
            Err(e) => {
                lines.push(format!("the pane host is unreachable ({e}): cannot switch yet, retrying every pass"));
                return lines;
            }
        };
        let found = self.candidates(accounts, &account, leaving.as_ref());
        // Before the wall no account near its own is worth the move (switchrule.week_room_pct alone may admit one at 99).
        let room = self.rule.week_room;
        if only_computed { self.rule.week_room = room.min(near_wall::WALL_LOOK_PCT); }
        let (mut target, mut rows, proofs) = self.pick_plan(found.clone(), hard, self.rule.blind);
        self.rule.week_room = room;
        if leaving.is_some() && target.is_some() {
            target = rule::lasting(&self.rule, &rows, self.now, self.now + 259_200.0);
        }
        self.rule.say_last_resort(&mut rows, target);
        let (evidence, proven) = self.evidence(&rows, &account);
        self.set("candidate_evidence", evidence);
        self.set("switch_proven", proven);
        lines.push(format!("candidates{}:", if hard { format!(" (HARD WALL: {})", refused.clone().or(hard_read.clone()).unwrap_or_default()) } else { String::new() }));
        lines.extend(Self::row_lines(&rows));
        lines.extend(proofs);
        let mut blind_lines = Vec::new();
        if self.dry && !self.rule.blind {
            let (bt, brows, bproofs) = self.pick_plan(found, hard, true);
            if !bproofs.is_empty() || brows.iter().any(|r| r.basis.as_deref() == Some(OBSERVED)) {
                blind_lines.push("with switchrule.blind_destination on (it is off: no real pass takes this yet):".into());
                blind_lines.extend(Self::row_lines(&brows).into_iter().chain(bproofs).map(|l| format!("  {l}")));
                blind_lines.push(format!("  {}", Self::blind_answer(bt.map(|i| &brows[i]))));
            }
        }
        let Some(t) = target.map(|i| rows[i].clone()) else {
            if let Some(l) = leaving.as_ref().filter(|l| l.alone) {
                self.nowhere_to_go(&account, l, &rows, &mut lines);
                lines.extend(blind_lines);
                return lines;
            }
            if only_computed {
                // The last account with room is used to its end: nobody is told of a wall that is not there yet.
                lines.push("no other account has room, so this one is used to its end: nothing switched".into());
                lines.extend(blind_lines);
                return lines;
            }
            let unlive: Vec<String> = rows.iter().filter(|r| r.unlive).map(|r| format!("{} ({})", r.email, r.basis.as_deref().unwrap_or("none"))).collect();
            if unlive.is_empty() {
                lines.push("no eligible account has weekly headroom: nothing switched, still watching".into());
                self.say(&format!("fleet-autoswitch: {account} hit its {fire}. No other Claude account has room, so nothing was switched; still watching."));
            } else {
                lines.push(format!("no account read live this pass has room; passed over for no live reading: {} (switchrule.require_live_reading): nothing switched, still watching", unlive.join(", ")));
                self.say(&format!("fleet-autoswitch: {account} hit its {fire}. No account read live this pass has room, and {} were passed over for no live reading \
(switchrule.require_live_reading), so nothing was switched; still watching.", unlive.join(", ")));
            }
            self.page_headroom(&rows, false, &mut lines);
            lines.extend(blind_lines);
            return lines;
        };
        self.clear_headroom_page();
        let pick = Self::pick_said(&t);
        let resort = self.last_resort_said(&rows, &t);
        let (planned, plan) = self.retarget(&t.home, true);
        let guard = self.s.text("seats.orca_switch_guard");
        let exposure = self.seams.host_exposure().unwrap_or_else(|e| Some(format!("its switch reader failed ({e})")));
        if self.dry {
            if t.proof.as_deref() == Some(PENDING) {
                lines.push(Self::blind_answer(Some(&t)));
            }
            lines.push(format!("WOULD select host account {} -> {pick}{resort}", t.id));
            if let Some(why) = &exposure {
                lines.push(if guard == "refuse" { format!("WOULD BE REFUSED at the host's door, nothing switched: {why}") }
                           else { format!("WOULD switch despite the host's exposure (seats.orca_switch_guard warn): {why}") });
            }
            lines.push(format!("WOULD retarget the fleet home onto {} ({plan})", t.home));
            lines.extend(self.dialogs(&now_on, Ok(accounts), false).0);
            lines.extend(blind_lines);
            return lines;
        }
        if !planned {
            lines.push(format!("switch to {} REFUSED before the host was touched: {plan}", t.email));
            self.say(&format!("fleet-autoswitch RED: {account} hit its {fire}; the pick {} has no home the fleet home can follow ({plan}), so nothing was switched.", t.email));
            return lines;
        }
        // The proofs can take minutes: a sign-in completed meanwhile is the cure, and the move it makes needless is not made.
        if leaving.as_ref().is_some_and(|l| l.alone) && self.leaving(&now_on, &account, &mut Vec::new()).is_none() {
            lines.push(format!("login end {account}: its login no longer reads as ending (signed in again while this pass ran): nothing switched"));
            return lines;
        }
        let selected = match &exposure {
            Some(why) if guard == "refuse" => Err(format!("the host refuses: the switch would disturb running panes ({why})")),
            _ => {
                let res = self.seams.host_select(&t.id);
                self.invalidate_pass_reads();
                res
            }
        };
        if let Err(refusal) = selected {
            lines.push(format!("switch to {} FAILED: {refusal}", t.email));
            if self.get("host_refused").as_str() != Some(&refusal) {
                self.set("host_refused", json!(refusal));
                self.say(&format!("fleet-autoswitch RED: {account} hit its {fire} but the pane host refused the switch to {} ({refusal}).", t.email));
            }
            return lines;
        }
        match &exposure {
            Some(why) => {
                let seats: Vec<String> = self.pass_census().unwrap_or_default().iter().filter(|p| p.claude && !p.child)
                    .filter(|p| p.home.as_deref().and_then(|h| real(Path::new(h))) == Some(now_on.clone())).filter_map(|p| p.seat.clone()).collect();
                let mut line = format!("switching despite the host's exposure (seats.orca_switch_guard warn): {why}; seats on {account}'s home: {}",
                                       if seats.is_empty() { "none named".into() } else { seats.join(", ") });
                if self.get("host_exposed").as_str() != Some(why) {
                    let posted = self.say(&format!("fleet-autoswitch WARN: switching {account} to {} although {why}. Seats on {account}'s home, which the host may restart: {}. \
seats.orca_switch_guard is warn; set it to refuse once the host keeps running panes.", t.email, seats.join(", ")));
                    if posted == "posted" { self.set("host_exposed", json!(why)) } else { line += &format!("; warning not delivered: {posted}") }
                }
                lines.push(line);
            }
            None if !self.get("host_exposed").is_null() => self.set("host_exposed", Value::Null),
            None => {}
        }
        lines.push(self.seams.prepare_home(&t.home).unwrap_or_else(|e| format!("harness keys: NOT rendered onto {} ({e}); its own file's compaction and cache lifetime run until the next release selection", t.home)));
        let (ok, detail) = self.retarget(&t.home, false);
        lines.push(format!("retarget: {detail}"));
        let after = self.alias_target();
        let verified = ok && after.is_some() && after == real(Path::new(&t.home)) && after.as_ref().and_then(|a| email_of(a, max)).as_deref() == Some(t.email.as_str());
        for (k, v) in [("last_switch_epoch", json!(self.now)), ("retiring", json!(account)), ("target", json!(t.email)), ("host_refused", Value::Null),
                       ("target_id", json!(t.id)), ("basis", json!(t.basis)), ("verify", json!(detail)),
                       ("last", json!(format!("{} {}", if verified { "switched" } else { "switch failed" }, crate::clock::utc_stamp(self.now))))] {
            self.set(k, v);
        }
        lines.push(format!("switch {} ({}): {detail}", if verified { "VERIFIED" } else { "NOT VERIFIED" }, t.basis.as_deref().unwrap_or("?")));
        if ok {
            lines.push(self.seams.after_switch().unwrap_or_else(|e| format!("precompute: the guard pass after the switch is {e}; the kernel's next pass forces the new home")));
            self.invalidate_pass_reads();
        }
        if verified {
            self.rearm_login_end();
            self.say(&format!("fleet-autoswitch: switched the fleet from {account} ({fire}) to {pick}; the fleet home follows it.{resort}"));
            let to = after.unwrap_or_default();
            lines.extend(self.after_move(&now_on, &to, Ok(accounts)));
            lines.extend(helpers::tell(self, Some(&now_on)));
        } else {
            let body = format!("fleet-autoswitch RED: switched the pane host to {} but the fleet home did not follow ({detail}); its seats keep burning {account}.", t.email);
            self.say(&body);
            if self.phone_alarm_enabled("verify") {
                self.phone_alarm("Autoswitch selected a destination, but could not verify that the fleet home followed.", &mut lines);
            }
        }
        lines
    }
}

pub(super) fn host_reading_why(a: &HostAccount, peers: &[&HostAccount], any_host_reading: bool) -> Option<String> {
    let duplicate = peers.len() > 1;
    let any_peer_ok = peers.iter().any(|p| p.reading.is_ok());
    let any_peer_reading = peers.iter().any(|p| !p.reading.is_unread());
    match &a.reading {
        MeterReading::Ok { .. } => None,
        MeterReading::Failed { why, .. } => {
            // A read that failed for another reason (no network, a 429, still fetching) says nothing about the sign-in: it
            // puts this copy behind one that reads ok, and never leaves a walled fleet with no account to go to.
            if !any_peer_ok && !crate::orcaread::sign_in_ended(why) {
                return None;
            }
            Some(format!("pane host did not read ok ({why})"))
        }
        MeterReading::Unread => {
            if !(duplicate && (any_peer_ok || any_peer_reading || any_host_reading)) {
                return None;
            }
            if any_peer_ok {
                return Some("pane host has no reading for this copy (another copy reads ok)".into());
            }
            let reasons: Vec<String> = peers
                .iter()
                .filter_map(|p| p.reading.failed_why().map(|w| format!("{}: {w}", p.id)))
                .collect();
            if reasons.is_empty() {
                Some("pane host did not read ok (none of its managed copies has a rate-limit reading)".into())
            } else {
                Some(format!("pane host did not read ok (no reading for this copy; {})", reasons.join("; ")))
            }
        }
    }
}

fn digest(token: &str) -> String {
    fleetd_infra::crypto::sha256_hex(token.as_bytes())[..8].to_owned()
}

/// The subagent a failed task notification names: Agent "<name>" failed (its quotes escaped or not).
fn agent_name(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("Agent ") {
        rest = &rest[i + "Agent ".len()..];
        let after = rest.strip_prefix('\\').unwrap_or(rest);
        let Some(body) = after.strip_prefix('"') else { continue };
        let end = body.find(['"', '\\']).unwrap_or(body.len());
        let tail = &body[end..];
        if end > 0 && body[..end].chars().count() <= 120 && tail.strip_prefix('\\').unwrap_or(tail).starts_with("\" failed") {
            return Some(body[..end].to_owned());
        }
    }
    None
}

const TRANSCRIPT_CACHE_MAX_ENTRIES: usize = 256;
const TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE: usize = 2048;
const REFUSAL_CACHE_MAX_ENTRIES: usize = 256;
const REFUSAL_CACHE_MAX_ROWS_PER_FILE: usize = 2048;
const EMAIL_CACHE_MAX_ENTRIES: usize = 256;
const TRANSCRIPT_PROBE_BYTES: usize = 4096;

type TranscriptStamp = fleetd_infra::filecache::FileStamp;

#[derive(Clone, Debug)]
struct CachedEmail {
    tick: u64,
    stamp: TranscriptStamp,
    email: Option<String>,
}

#[derive(Clone, Debug)]
struct CachedRefusals {
    tick: u64,
    stamp: TranscriptStamp,
    base_offset: u64,
    base_probe: Vec<u8>,
    cursor_offset: u64,
    tail_probe: Vec<u8>,
    window_start: Option<u64>,
    widened: bool,
    rows: Vec<(u64, Value)>,
    over_offsets: Vec<u64>,
}

struct FusedTailTargets<'a> {
    resume_max: u64,
    helper_words: &'a [String],
    helper_words_key: String,
    refusal_max: u64,
}

#[derive(Clone, Debug)]
struct CachedLastWord {
    tick: u64,
    stamp: TranscriptStamp,
    window_start: u64,
    head_probe: Vec<u8>,
    cursor_offset: u64,
    tail_probe: Vec<u8>,
    widened: bool,
    best: Option<(Value, f64, u64)>,
}

#[derive(Clone, Debug)]
struct CachedNotif {
    line_start: u64,
    at: f64,
    id: String,
    walled: bool,
    name: Option<String>,
    /// The reset a limit failure's own words state.
    until: Option<f64>,
}

#[derive(Clone, Debug)]
struct CachedWalledNotifs {
    tick: u64,
    stamp: TranscriptStamp,
    window_start: u64,
    head_probe: Vec<u8>,
    cursor_offset: u64,
    tail_probe: Vec<u8>,
    widened: bool,
    entries: Vec<CachedNotif>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedPairStamp {
    packed: TranscriptStamp,
    plain: Option<TranscriptStamp>,
}

#[derive(Clone, Debug)]
struct CachedPackedWalledNotifs {
    tick: u64,
    pair: PackedPairStamp,
    entries: Vec<CachedNotif>,
}

#[derive(Clone, Debug)]
struct CachedPackedRefusals {
    tick: u64,
    pair: PackedPairStamp,
    dev: u64,
    ino: u64,
    decoded_offset: u64,
    full_rows: Option<Vec<Value>>,
    problem: Option<String>,
}

#[derive(Default)]
struct TranscriptTailCache {
    tick: u64,
    last_word: BTreeMap<(PathBuf, u64), CachedLastWord>,
    walled_notifs: BTreeMap<(PathBuf, u64, String), CachedWalledNotifs>,
    packed_walled_notifs: BTreeMap<(PathBuf, u64, String), CachedPackedWalledNotifs>,
    refusals: BTreeMap<(PathBuf, u64), CachedRefusals>,
    packed_refusals: BTreeMap<(PathBuf, u64), CachedPackedRefusals>,
    email_of: BTreeMap<(PathBuf, u64), CachedEmail>,
}

impl TranscriptTailCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn approx_bytes(&self) -> u64 {
        let mut total = 0u64;
        for ((path, _), entry) in &self.last_word {
            let best_bytes = entry.best.as_ref().map_or(0, |(v, _, _)| v.to_string().len() as u64);
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(entry.head_probe.len() as u64)
                .saturating_add(entry.tail_probe.len() as u64)
                .saturating_add(best_bytes)
                .saturating_add(128);
        }
        for ((path, _, words_key), entry) in &self.walled_notifs {
            let entries_bytes: u64 = entry.entries.iter().map(|e| {
                e.id.len() as u64 + e.name.as_ref().map_or(0, |n| n.len() as u64) + 64
            }).sum();
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(words_key.len() as u64)
                .saturating_add(entry.head_probe.len() as u64)
                .saturating_add(entry.tail_probe.len() as u64)
                .saturating_add(entries_bytes)
                .saturating_add(128);
        }
        for ((path, _), entry) in &self.refusals {
            let rows_bytes: u64 = entry.rows.iter().map(|(_, v)| v.to_string().len() as u64 + 32).sum();
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(entry.base_probe.len() as u64)
                .saturating_add(entry.tail_probe.len() as u64)
                .saturating_add(rows_bytes)
                .saturating_add((entry.over_offsets.len() * 8) as u64)
                .saturating_add(128);
        }
        for ((path, _), entry) in &self.email_of {
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(entry.email.as_ref().map_or(0, |e| e.len() as u64))
                .saturating_add(64);
        }
        for ((path, _, words_key), entry) in &self.packed_walled_notifs {
            let entries_bytes: u64 = entry.entries.iter().map(|e| {
                e.id.len() as u64 + e.name.as_ref().map_or(0, |n| n.len() as u64) + 64
            }).sum();
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(words_key.len() as u64)
                .saturating_add(entries_bytes)
                .saturating_add(96);
        }
        for ((path, _), entry) in &self.packed_refusals {
            let rows_bytes: u64 = entry.full_rows.as_ref().map_or(0, |rows| {
                rows.iter().map(|v| v.to_string().len() as u64 + 32).sum()
            });
            total = total
                .saturating_add(path.as_os_str().len() as u64)
                .saturating_add(rows_bytes)
                .saturating_add(entry.problem.as_ref().map_or(0, |p| p.len() as u64))
                .saturating_add(96);
        }
        total
    }
}

static TRANSCRIPT_TAIL_CACHE: OnceLock<Mutex<TranscriptTailCache>> = OnceLock::new();

fn transcript_tail_cache() -> &'static Mutex<TranscriptTailCache> {
    TRANSCRIPT_TAIL_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "planner.autoswitch.transcript_tail",
                "autoswitch/mod.rs:TRANSCRIPT_TAIL_CACHE",
                "stat-keyed incremental transcript tail summaries for autoswitch refusals, last_word, walled_agents, and email_of",
            )
            .bound(TRANSCRIPT_CACHE_MAX_ENTRIES * 3 + REFUSAL_CACHE_MAX_ENTRIES * 2 + EMAIL_CACHE_MAX_ENTRIES);
            let Some(cache) = TRANSCRIPT_TAIL_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(cache, |r, guard| {
                r.entries(
                    guard.last_word.len()
                        + guard.walled_notifs.len()
                        + guard.packed_walled_notifs.len()
                        + guard.refusals.len()
                        + guard.packed_refusals.len()
                        + guard.email_of.len(),
                )
                .bytes(guard.approx_bytes())
            })])
        });
        Mutex::new(TranscriptTailCache::default())
    })
}

fn packed_pair_stamp(path: &Path) -> Result<(PackedPairStamp, u64, u64, bool), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let disk = std::fs::symlink_metadata(path).map_err(kind)?;
    if !disk.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let plain_path = fleetd_infra::transcript::plain_name(path);
    let mut packed_os = plain_path.as_os_str().to_owned();
    packed_os.push(".zst");
    let packed_path = PathBuf::from(packed_os);
    let packed_meta = std::fs::symlink_metadata(&packed_path).map_err(kind)?;
    if !packed_meta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let (packed, packed_settled) = transcript_stamp(&packed_meta);
    let (plain, plain_settled) = match std::fs::symlink_metadata(&plain_path) {
        Ok(m) if m.file_type().is_file() => {
            let (s, settled) = transcript_stamp(&m);
            (Some(s), settled)
        }
        Ok(_) => return Err("InvalidInput".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, true),
        Err(e) => return Err(kind(e)),
    };
    Ok((PackedPairStamp { packed, plain }, disk.dev(), disk.ino(), packed_settled && plain_settled))
}

fn parse_tail_slice_rows(data: &[u8], begin: u64, needle: &str) -> Option<(Vec<(u64, Value)>, u64)> {
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if begin > 0 && start >= complete {
        return None;
    }
    let mut rows = Vec::new();
    let mut rel = 0usize;
    for line in data[start..complete].split(|b| *b == b'\n') {
        let line_start = begin + start as u64 + rel as u64;
        rel += line.len() + 1;
        if line.is_empty() {
            continue;
        }
        if std::str::from_utf8(line).is_ok_and(|s| s.contains(needle)) {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                if v.is_object() {
                    rows.push((line_start, v));
                }
            }
        }
    }
    Some((rows, begin + complete as u64))
}

fn cached_packed_refusal_rows(
    path: &Path,
    max: u64,
    cursor: Option<&Value>,
) -> Result<(Vec<Value>, Value, Option<String>), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let (pair, dev, ino, settled) = packed_pair_stamp(path)?;
    let key = (path.to_path_buf(), max);
    let held_offset = cursor
        .filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
        .and_then(|c| c["offset"].as_u64());
    if settled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.packed_refusals.get_mut(&key) {
            if entry.pair == pair && entry.dev == dev && entry.ino == ino {
                if held_offset == Some(entry.decoded_offset) {
                    entry.tick = tick;
                    let off = entry.decoded_offset;
                    return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": off}), None));
                }
                if held_offset.is_none_or(|o| o > entry.decoded_offset) {
                    if let Some(rows) = &entry.full_rows {
                        entry.tick = tick;
                        let off = entry.decoded_offset;
                        return Ok((rows.clone(), json!({"dev": dev, "ino": ino, "offset": off}), entry.problem.clone()));
                    }
                }
            }
        }
    }

    let tail_res = if held_offset.is_none() {
        let (tail_bytes, total_len) = fleetd_infra::transcript::tail_and_length(path, max).map_err(kind)?;
        let begin = total_len.saturating_sub(tail_bytes.len() as u64);
        parse_tail_slice_rows(&tail_bytes, begin, "\"isApiErrorMessage\"").map(|(rows, offset)| {
            let out_rows: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
            (out_rows, json!({"dev": dev, "ino": ino, "offset": offset}), None)
        })
    } else {
        None
    };
    let (out_rows, cur_json, problem) = match tail_res {
        Some(done) => done,
        None => Pass::tail_rows(path, max, "\"isApiErrorMessage\"", cursor)?,
    };

    if settled {
        if let Some(decoded_offset) = cur_json["offset"].as_u64() {
            if packed_pair_stamp(path).ok().is_some_and(|(post, d, i, ok)| ok && post == pair && d == dev && i == ino) {
                let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = guard.next_tick();
                let prev_full = guard
                    .packed_refusals
                    .get(&key)
                    .filter(|e| e.pair == pair && e.dev == dev && e.ino == ino && e.decoded_offset == decoded_offset)
                    .and_then(|e| e.full_rows.clone());
                let full_rows = if held_offset.is_none() {
                    (out_rows.len() <= REFUSAL_CACHE_MAX_ROWS_PER_FILE).then(|| out_rows.clone())
                } else {
                    prev_full
                };
                if !guard.packed_refusals.contains_key(&key) && guard.packed_refusals.len() >= REFUSAL_CACHE_MAX_ENTRIES {
                    if let Some(oldest) = guard.packed_refusals.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) {
                        guard.packed_refusals.remove(&oldest);
                    }
                }
                guard.packed_refusals.insert(
                    key,
                    CachedPackedRefusals { tick, pair, dev, ino, decoded_offset, full_rows, problem: problem.clone() },
                );
            }
        }
    }
    Ok((out_rows, cur_json, problem))
}

struct FusedStream {
    rows: Vec<(u64, Value)>,
    offset: u64,
    over_offsets: Vec<u64>,
    tail_probe: Option<Vec<u8>>,
}

/// Stream `[from..EOF]` once for `session_refusals`, piggybacking any warm `walled_notifs` or `last_word` entry
/// whose cursor already stands at `from` so steady-state `autoswitch-pass` reads each growing main transcript once.
fn stream_rows_fused(
    probe_file: &std::fs::File,
    path: &Path,
    canonical_path: &Path,
    stamp: TranscriptStamp,
    from: u64,
    skip: bool,
    fused: &FusedTailTargets<'_>,
) -> Result<FusedStream, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let wn_keys: Vec<(PathBuf, u64, String)> = if canonical_path != path {
        vec![
            (path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone()),
            (canonical_path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone()),
        ]
    } else {
        vec![(path.to_path_buf(), fused.resume_max, fused.helper_words_key.clone())]
    };
    let lw_keys: Vec<(PathBuf, u64)> = if canonical_path != path {
        vec![(path.to_path_buf(), fused.refusal_max), (canonical_path.to_path_buf(), fused.refusal_max)]
    } else {
        vec![(path.to_path_buf(), fused.refusal_max)]
    };

    let (mut wn_cand, mut lw_cand) = (None, None);
    if !skip {
        let guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        for k in &wn_keys {
            if let Some(entry) = guard.walled_notifs.get(k) {
                if !entry.widened
                    && entry.stamp.dev == stamp.dev
                    && entry.stamp.ino == stamp.ino
                    && stamp.len > entry.stamp.len
                    && entry.cursor_offset == from
                    && stamp.len - from < fused.resume_max
                {
                    wn_cand = Some((k.clone(), entry.clone()));
                    break;
                }
            }
        }
        for k in &lw_keys {
            if let Some(entry) = guard.last_word.get(k) {
                if !entry.widened
                    && entry.stamp.dev == stamp.dev
                    && entry.stamp.ino == stamp.ino
                    && stamp.len > entry.stamp.len
                    && entry.cursor_offset == from
                    && stamp.len - from < fused.refusal_max
                {
                    lw_cand = Some((k.clone(), entry.clone()));
                    break;
                }
            }
        }
    }

    if wn_cand.is_some() || lw_cand.is_some() {
        let probe_len = TRANSCRIPT_PROBE_BYTES.min(from as usize);
        let at_from = read_probe_at(probe_file, from - probe_len as u64, probe_len);
        let matches = |expected: &[u8]| {
            if expected.is_empty() {
                from == 0
            } else {
                at_from.as_ref().is_some_and(|actual| actual.ends_with(expected))
            }
        };
        if wn_cand.as_ref().is_some_and(|(_, e)| !matches(&e.tail_probe)) {
            wn_cand = None;
        }
        if lw_cand.as_ref().is_some_and(|(_, e)| !matches(&e.tail_probe)) {
            lw_cand = None;
        }
    }

    let stream_file = probe_file.try_clone().map_err(kind)?;
    let mut lines = fleetd_infra::lines::Lines::from_offset(stream_file, from).map_err(kind)?;
    let (mut ref_rows, mut wn_rows, mut lw_rows, mut over_offsets) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut offset = from;
    if skip {
        over_offsets.push(from);
        offset += lines.skip_line().map_err(kind)?;
    }
    while let Some(line) = lines.next_line().map_err(kind)? {
        if line.over_long {
            over_offsets.push(line.at);
            offset = line.at + line.len;
            continue;
        }
        if !line.terminated {
            break;
        }
        offset = line.at + line.len;
        let Ok(s) = std::str::from_utf8(line.bytes()) else { continue };
        let want_ref = s.contains("\"isApiErrorMessage\"");
        let want_wn = wn_cand.is_some() && s.contains("<task-notification>");
        let want_lw = lw_cand.is_some() && s.contains("\"message\"");
        if !(want_ref || want_wn || want_lw) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) else { continue };
        if !v.is_object() {
            continue;
        }
        if want_wn {
            wn_rows.push((line.at, v.clone()));
        }
        if want_lw {
            lw_rows.push((line.at, v.clone()));
        }
        if want_ref {
            ref_rows.push((line.at, v));
        }
    }

    let tail_len = TRANSCRIPT_PROBE_BYTES.min(offset as usize);
    let tail_probe = read_probe_at(probe_file, offset - tail_len as u64, tail_len);

    if let Some((wn_key, wn_entry)) = wn_cand {
        let new_begin = stamp.len.saturating_sub(fused.resume_max);
        let mut merged: Vec<CachedNotif> = wn_entry
            .entries
            .into_iter()
            .filter(|e| new_begin == 0 || e.line_start > new_begin)
            .collect();
        merged.extend(parse_walled_notifs(wn_rows, fused.helper_words));
        let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
        let head_probe = if new_begin == wn_entry.window_start && wn_entry.head_probe.len() == head_len {
            Some(wn_entry.head_probe)
        } else {
            read_probe_at(probe_file, new_begin, head_len)
        };
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        if merged.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
            if let (Some(head_probe), Some(tp)) = (head_probe, tail_probe.clone()) {
                let tick = guard.next_tick();
                guard.walled_notifs.insert(wn_key, CachedWalledNotifs {
                    tick,
                    stamp,
                    window_start: new_begin,
                    head_probe,
                    cursor_offset: offset,
                    tail_probe: tp,
                    widened: false,
                    entries: merged,
                });
            } else {
                guard.walled_notifs.remove(&wn_key);
            }
        } else {
            guard.walled_notifs.remove(&wn_key);
        }
    }

    if let Some((lw_key, lw_entry)) = lw_cand {
        let new_best = pick_best_message(lw_entry.best, lw_rows);
        let new_begin = stamp.len.saturating_sub(fused.refusal_max);
        let window_ok = match &new_best {
            None => true,
            Some((_, _, line_start)) => new_begin == 0 || *line_start > new_begin,
        };
        if window_ok {
            let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
            let head_probe = if new_begin == lw_entry.window_start && lw_entry.head_probe.len() == head_len {
                Some(lw_entry.head_probe)
            } else {
                read_probe_at(probe_file, new_begin, head_len)
            };
            if let (Some(head_probe), Some(tp)) = (head_probe, tail_probe.clone()) {
                let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = guard.next_tick();
                guard.last_word.insert(lw_key, CachedLastWord {
                    tick,
                    stamp,
                    window_start: new_begin,
                    head_probe,
                    cursor_offset: offset,
                    tail_probe: tp,
                    widened: false,
                    best: new_best,
                });
            }
        }
    }

    Ok(FusedStream { rows: ref_rows, offset, over_offsets, tail_probe })
}

fn store_refusal_cache(key: (PathBuf, u64), entry: Option<CachedRefusals>) {
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    match entry {
        Some(mut e) if e.rows.len() <= REFUSAL_CACHE_MAX_ROWS_PER_FILE => {
            e.tick = guard.next_tick();
            if !guard.refusals.contains_key(&key) && guard.refusals.len() >= REFUSAL_CACHE_MAX_ENTRIES {
                if let Some(oldest) = guard.refusals.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) {
                    guard.refusals.remove(&oldest);
                }
            }
            guard.refusals.insert(key, e);
        }
        _ => {
            guard.refusals.remove(&key);
        }
    }
}

/// Stat-and-probe cached equivalent of `Pass::tail_rows(path, max, "\"isApiErrorMessage\"", cursor)` for
/// `Pass::session_refusals`. Reuses incremental in-memory cursors across `--dry-run` passes (which never flush
/// `autoswitch.json`) and fuses warm `walled_notifs` / `last_word` delta updates into the same single read.
fn cached_refusal_rows(
    path: &Path,
    max: u64,
    cursor: Option<&Value>,
    fused: &FusedTailTargets<'_>,
) -> Result<(Vec<Value>, Value, Option<String>), String> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        return cached_packed_refusal_rows(path, max, cursor);
    }
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
    let (stamp, settled) = transcript_stamp(&meta);
    let line_max = fleetd_infra::lines::line_max() as u64;
    let held = cursor
        .filter(|c| c["dev"].as_u64() == Some(dev) && c["ino"].as_u64() == Some(ino))
        .and_then(|c| c["offset"].as_u64())
        .filter(|o| *o <= len && len - *o <= line_max);
    if let Some(from) = held {
        if from == len {
            return Ok((Vec::new(), json!({"dev": dev, "ino": ino, "offset": from}), None));
        }
    }

    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = (canonical_path.clone(), max);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.refusals.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };

    if let Some(entry) = existing {
        if entry.stamp == stamp && !entry.widened {
            let covers = match held {
                Some(from) => entry.base_offset <= from && from <= entry.cursor_offset,
                None => entry.window_start == Some(len.saturating_sub(max)),
            };
            if covers {
                let ok = settled
                    || (verify_probe_at(&file, entry.base_offset, &entry.base_probe)
                        && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
                if ok {
                    let min_at = held.unwrap_or(0);
                    let rows: Vec<Value> = entry.rows.into_iter().filter(|(at, _)| *at >= min_at).map(|(_, v)| v).collect();
                    let over = entry.over_offsets.iter().filter(|&&at| at >= min_at).count() as u64;
                    return Ok((rows, json!({"dev": dev, "ino": ino, "offset": entry.cursor_offset}), Pass::over_problem(over, line_max)));
                }
            }
        } else if !entry.widened
            && entry.stamp.dev == dev
            && entry.stamp.ino == ino
            && len > entry.stamp.len
            && entry.cursor_offset <= len
            && len - entry.cursor_offset <= line_max
        {
            let covers = match held {
                Some(from) => entry.base_offset <= from && from <= entry.cursor_offset,
                None => len - entry.cursor_offset < max && entry.window_start.is_some_and(|ws| ws <= len.saturating_sub(max)),
            };
            if covers && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe) {
                let FusedStream { rows: delta_rows, offset: new_offset, over_offsets: delta_over, tail_probe } =
                    stream_rows_fused(&file, path, &canonical_path, stamp, entry.cursor_offset, false, fused)?;
                let mut merged_rows = entry.rows;
                merged_rows.extend(delta_rows);
                let mut merged_over = entry.over_offsets;
                merged_over.extend(delta_over);
                let (new_base, new_window_start) = match held {
                    Some(from) => {
                        merged_rows.retain(|(at, _)| *at >= from);
                        merged_over.retain(|&at| at >= from);
                        (from, None)
                    }
                    None => {
                        let new_begin = len.saturating_sub(max);
                        merged_rows.retain(|(at, _)| new_begin == 0 || *at > new_begin);
                        merged_over.retain(|&at| new_begin == 0 || at > new_begin);
                        (if new_begin == 0 { 0 } else { new_offset }, Some(new_begin))
                    }
                };
                let base_len = TRANSCRIPT_PROBE_BYTES.min(len.saturating_sub(new_base) as usize);
                let base_probe = if new_base == entry.base_offset && entry.base_probe.len() == base_len {
                    Some(entry.base_probe)
                } else {
                    read_probe_at(&file, new_base, base_len)
                };
                let out_rows: Vec<Value> = merged_rows.iter().map(|(_, v)| v.clone()).collect();
                let over_count = merged_over.len() as u64;
                let cached = base_probe.zip(tail_probe).map(|(bp, tp)| CachedRefusals {
                    tick: 0,
                    stamp,
                    base_offset: new_base,
                    base_probe: bp,
                    cursor_offset: new_offset,
                    tail_probe: tp,
                    window_start: new_window_start,
                    widened: false,
                    rows: merged_rows,
                    over_offsets: merged_over,
                });
                store_refusal_cache(key, cached);
                return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": new_offset}), Pass::over_problem(over_count, line_max)));
            }
        }
    }

    if let Some(from) = held {
        let FusedStream { rows, offset: new_offset, over_offsets, tail_probe } =
            stream_rows_fused(&file, path, &canonical_path, stamp, from, false, fused)?;
        let base_len = TRANSCRIPT_PROBE_BYTES.min(len.saturating_sub(from) as usize);
        let base_probe = read_probe_at(&file, from, base_len);
        let out_rows: Vec<Value> = rows.iter().map(|(_, v)| v.clone()).collect();
        let over_count = over_offsets.len() as u64;
        let cached = base_probe.zip(tail_probe).map(|(bp, tp)| CachedRefusals {
            tick: 0,
            stamp,
            base_offset: from,
            base_probe: bp,
            cursor_offset: new_offset,
            tail_probe: tp,
            window_start: None,
            widened: false,
            rows,
            over_offsets,
        });
        store_refusal_cache(key, cached);
        return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": new_offset}), Pass::over_problem(over_count, line_max)));
    }

    let begin = len.saturating_sub(max);
    let mut data = Vec::new();
    file.seek(SeekFrom::Start(begin)).map_err(kind)?;
    (&mut file).take(max).read_to_end(&mut data).map_err(kind)?;
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if start < complete {
        let mut rows = Vec::new();
        let mut rel = 0usize;
        for line in data[start..complete].split(|b| *b == b'\n') {
            let line_start = begin + start as u64 + rel as u64;
            rel += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            if std::str::from_utf8(line).is_ok_and(|s| s.contains("\"isApiErrorMessage\"")) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    if v.is_object() {
                        rows.push((line_start, v));
                    }
                }
            }
        }
        let cursor_offset = begin + complete as u64;
        let first_line_at = begin + start as u64;
        let base_len = TRANSCRIPT_PROBE_BYTES.min(data.len().saturating_sub(start));
        let base_probe = data[start..start + base_len].to_vec();
        let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
        let tail_probe = if complete >= tail_len {
            Some(data[complete - tail_len..complete].to_vec())
        } else {
            read_probe_at(&file, cursor_offset - tail_len as u64, tail_len)
        };
        let out_rows: Vec<Value> = rows.iter().map(|(_, v)| v.clone()).collect();
        let cached = tail_probe.map(|tp| CachedRefusals {
            tick: 0,
            stamp,
            base_offset: first_line_at,
            base_probe,
            cursor_offset,
            tail_probe: tp,
            window_start: Some(begin),
            widened: false,
            rows,
            over_offsets: Vec::new(),
        });
        store_refusal_cache(key, cached);
        return Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": cursor_offset}), None));
    }

    let (from, skip) = if begin == 0 {
        (0, false)
    } else if data.first() == Some(&b'\n') {
        (begin + 1, false)
    } else {
        match Pass::line_start(&file, begin, line_max) {
            Ok(from) => (from, false),
            Err(_) => (begin, true),
        }
    };
    let FusedStream { rows, offset, over_offsets, .. } = stream_rows_fused(&file, path, &canonical_path, stamp, from, skip, fused)?;
    store_refusal_cache(key, None);
    let out_rows: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
    Ok((out_rows, json!({"dev": dev, "ino": ino, "offset": offset}), Pass::over_problem(over_offsets.len() as u64, line_max)))
}

fn transcript_stamp(meta: &std::fs::Metadata) -> (TranscriptStamp, bool) {
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(meta);
    (stamp, stamp.settled())
}

fn read_probe_at(file: &std::fs::File, at: u64, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    if len == 0 {
        return Some(Vec::new());
    }
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, at).ok()?;
    Some(buf)
}

fn verify_probe_at(file: &std::fs::File, at: u64, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return true;
    }
    read_probe_at(file, at, expected.len()).is_some_and(|actual| actual == expected)
}

fn verify_tail_probe(file: &std::fs::File, cursor_offset: u64, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return cursor_offset == 0;
    }
    let Some(at) = cursor_offset.checked_sub(expected.len() as u64) else { return false };
    verify_probe_at(file, at, expected)
}

struct TailScan {
    window_start: u64,
    head_probe: Vec<u8>,
    cursor_offset: u64,
    tail_probe: Vec<u8>,
    widened: bool,
    rows: Vec<(u64, Value)>,
}

fn stream_rows_with_offsets(file: std::fs::File, from: u64, needle: &str, skip: bool) -> Result<(Vec<(u64, Value)>, u64), String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let mut lines = fleetd_infra::lines::Lines::from_offset(file, from).map_err(kind)?;
    let (mut rows, mut offset) = (Vec::new(), from);
    if skip {
        offset += lines.skip_line().map_err(kind)?;
    }
    while let Some(line) = lines.next_line().map_err(kind)? {
        if line.over_long {
            offset = line.at + line.len;
            continue;
        }
        if !line.terminated {
            break;
        }
        offset = line.at + line.len;
        if std::str::from_utf8(line.bytes()).is_ok_and(|s| s.contains(needle)) {
            if let Ok(v) = serde_json::from_slice::<Value>(line.bytes()) {
                if v.is_object() {
                    rows.push((line.at, v));
                }
            }
        }
    }
    Ok((rows, offset))
}

fn full_tail_scan(mut file: std::fs::File, len: u64, max: u64, needle: &str) -> Result<TailScan, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let line_max = fleetd_infra::lines::line_max() as u64;
    let begin = len.saturating_sub(max);
    let mut data = Vec::new();
    file.seek(SeekFrom::Start(begin)).map_err(kind)?;
    (&mut file).take(max).read_to_end(&mut data).map_err(kind)?;
    let start = if begin > 0 { data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1) } else { 0 };
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1).max(start);
    if start < complete {
        let mut rows = Vec::new();
        let mut rel = 0usize;
        for line in data[start..complete].split(|b| *b == b'\n') {
            let line_start = begin + start as u64 + rel as u64;
            rel += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            if std::str::from_utf8(line).is_ok_and(|s| s.contains(needle)) {
                if let Ok(v) = serde_json::from_slice::<Value>(line) {
                    if v.is_object() {
                        rows.push((line_start, v));
                    }
                }
            }
        }
        let cursor_offset = begin + complete as u64;
        let head_len = TRANSCRIPT_PROBE_BYTES.min(data.len());
        let head_probe = data[..head_len].to_vec();
        let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
        let tail_probe = if complete >= tail_len {
            data[complete - tail_len..complete].to_vec()
        } else {
            read_probe_at(&file, cursor_offset - tail_len as u64, tail_len).ok_or_else(|| "probe read failed".to_owned())?
        };
        return Ok(TailScan {
            window_start: begin,
            head_probe,
            cursor_offset,
            tail_probe,
            widened: false,
            rows,
        });
    }
    let (from, skip) = if begin == 0 {
        (0, false)
    } else if data.first() == Some(&b'\n') {
        (begin + 1, false)
    } else {
        match Pass::line_start(&file, begin, line_max) {
            Ok(from) => (from, false),
            Err(_) => (begin, true),
        }
    };
    let head_len = TRANSCRIPT_PROBE_BYTES.min(data.len());
    let head_probe = data[..head_len].to_vec();
    let probe_file = file.try_clone().map_err(kind)?;
    let (rows, cursor_offset) = stream_rows_with_offsets(file, from, needle, skip)?;
    let tail_len = TRANSCRIPT_PROBE_BYTES.min(cursor_offset as usize);
    let tail_probe = read_probe_at(&probe_file, cursor_offset - tail_len as u64, tail_len)
        .ok_or_else(|| "probe read failed".to_owned())?;
    Ok(TailScan {
        window_start: begin,
        head_probe,
        cursor_offset,
        tail_probe,
        widened: true,
        rows,
    })
}

fn pick_best_message(initial: Option<(Value, f64, u64)>, rows: Vec<(u64, Value)>) -> Option<(Value, f64, u64)> {
    let mut best = initial;
    for (line_start, r) in rows {
        if !matches!(r["type"].as_str(), Some("user" | "assistant")) || r["isSidechain"] == true || own_note(&r) {
            continue;
        }
        let Some(at) = r["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, prev_at, _)| at >= *prev_at) {
            best = Some((r, at, line_start));
        }
    }
    best
}

fn cached_last_word(path: &Path, max: u64) -> Result<Option<(Value, f64)>, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    let lmeta = std::fs::symlink_metadata(path).map_err(kind)?;
    if !lmeta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let key = (path.to_path_buf(), max);
    let (lstamp, lsettled) = transcript_stamp(&lmeta);
    if lsettled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.last_word.get_mut(&key) {
            if entry.stamp == lstamp {
                entry.tick = tick;
                return Ok(entry.best.as_ref().map(|(v, at, _)| (v.clone(), *at)));
            }
        }
    }
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (stamp, settled) = transcript_stamp(&meta);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.last_word.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };
    if let Some(entry) = existing {
        if entry.stamp == stamp {
            let ok = settled
                || (verify_probe_at(&file, entry.window_start, &entry.head_probe)
                    && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
            if ok {
                return Ok(entry.best.map(|(v, at, _)| (v, at)));
            }
        } else if !entry.widened
            && entry.stamp.dev == stamp.dev
            && entry.stamp.ino == stamp.ino
            && stamp.len > entry.stamp.len
            && entry.cursor_offset <= stamp.len
            && stamp.len - entry.cursor_offset < max
            && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe)
        {
            if let Ok(stream_file) = file.try_clone() {
                if let Ok((delta_rows, new_offset)) = stream_rows_with_offsets(stream_file, entry.cursor_offset, "\"message\"", false) {
                    let new_best = pick_best_message(entry.best.clone(), delta_rows);
                    let new_begin = stamp.len.saturating_sub(max);
                    let window_ok = match &new_best {
                        None => true,
                        Some((_, _, line_start)) => new_begin == 0 || *line_start > new_begin,
                    };
                    if window_ok {
                        let tail_len = TRANSCRIPT_PROBE_BYTES.min(new_offset as usize);
                        let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
                        let head_probe = if new_begin == entry.window_start && entry.head_probe.len() == head_len {
                            Some(entry.head_probe)
                        } else {
                            read_probe_at(&file, new_begin, head_len)
                        };
                        let tail_probe = read_probe_at(&file, new_offset - tail_len as u64, tail_len);
                        let ans = new_best.as_ref().map(|(v, at, _)| (v.clone(), *at));
                        if let (Some(head_probe), Some(tail_probe)) = (head_probe, tail_probe) {
                            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                            let tick = guard.next_tick();
                            guard.last_word.insert(key, CachedLastWord {
                                tick,
                                stamp,
                                window_start: new_begin,
                                head_probe,
                                cursor_offset: new_offset,
                                tail_probe,
                                widened: false,
                                best: new_best,
                            });
                        }
                        return Ok(ans);
                    }
                }
            }
        }
    }
    let scan = full_tail_scan(file, stamp.len, max, "\"message\"")?;
    let best = pick_best_message(None, scan.rows);
    let ans = best.as_ref().map(|(v, at, _)| (v.clone(), *at));
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    let tick = guard.next_tick();
    if !guard.last_word.contains_key(&key) && guard.last_word.len() >= TRANSCRIPT_CACHE_MAX_ENTRIES {
        if let Some(oldest) = guard.last_word.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) {
            guard.last_word.remove(&oldest);
        }
    }
    guard.last_word.insert(key, CachedLastWord {
        tick,
        stamp,
        window_start: scan.window_start,
        head_probe: scan.head_probe,
        cursor_offset: scan.cursor_offset,
        tail_probe: scan.tail_probe,
        widened: scan.widened,
        best,
    });
    Ok(ans)
}

fn parse_walled_notifs(rows: Vec<(u64, Value)>, words: &[String]) -> Vec<CachedNotif> {
    let tag = |text: &str, open: &str, close: &str| {
        text.split_once(open).and_then(|(_, r)| r.split_once(close)).map(|(v, _)| v.trim().to_owned())
    };
    let mut out = Vec::new();
    for (line_start, row) in rows {
        let Some(at) = row["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64()) else {
            continue;
        };
        let text = if row["type"] == "queue-operation" { row["content"].as_str().unwrap_or_default().to_owned() } else { error_text(&row) };
        let Some(id) = tag(&text, "<task-id>", "</task-id>") else { continue };
        // Why it ended is the notice's summary; its result is the helper's own words, which may quote a limit.
        let summary = tag(&text, "<summary>", "</summary>");
        let summary = summary.as_deref().unwrap_or(&text);
        let walled = tag(&text, "<status>", "</status>").as_deref() == Some("failed")
            && rule::is_refusal(words, summary, Some("rate_limit"), None);
        let until = if walled { fleetd_seats::health::dated_wait(summary, at, None).0 } else { None };
        let name = agent_name(&text);
        out.push(CachedNotif { line_start, at, id, walled, name, until });
    }
    out
}

fn cached_walled_notifs(path: &Path, max: u64, words: &[String]) -> Result<Vec<CachedNotif>, String> {
    let kind = |e: std::io::Error| format!("{:?}", e.kind());
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let (pair, _, _, settled) = packed_pair_stamp(path)?;
        let words_key = fleetd_infra::crypto::sha256_hex(words.join("\0").as_bytes());
        let key = (path.to_path_buf(), max, words_key);
        if settled {
            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            if let Some(entry) = guard.packed_walled_notifs.get_mut(&key) {
                if entry.pair == pair {
                    entry.tick = tick;
                    return Ok(entry.entries.clone());
                }
            }
        }
        let (tail_bytes, total_len) = fleetd_infra::transcript::tail_and_length(path, max).map_err(kind)?;
        let begin = total_len.saturating_sub(tail_bytes.len() as u64);
        let rows = match parse_tail_slice_rows(&tail_bytes, begin, "<task-notification>") {
            Some((rows, _)) => rows,
            None => {
                let file = fleetd_infra::transcript::open_own(path).map_err(kind)?;
                let len = file.metadata().map_err(kind)?.len();
                full_tail_scan(file, len, max, "<task-notification>")?.rows
            }
        };
        let entries = parse_walled_notifs(rows, words);
        if settled && packed_pair_stamp(path).ok().is_some_and(|(post, _, _, ok)| ok && post == pair) {
            let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.next_tick();
            if !guard.packed_walled_notifs.contains_key(&key)
                && guard.packed_walled_notifs.len() >= TRANSCRIPT_CACHE_MAX_ENTRIES
            {
                if let Some(oldest) = guard
                    .packed_walled_notifs
                    .iter()
                    .min_by_key(|(_, v)| v.tick)
                    .map(|(k, _)| k.clone())
                {
                    guard.packed_walled_notifs.remove(&oldest);
                }
            }
            guard.packed_walled_notifs.insert(key, CachedPackedWalledNotifs { tick, pair, entries: entries.clone() });
        }
        return Ok(entries);
    }
    let lmeta = std::fs::symlink_metadata(path).map_err(kind)?;
    if !lmeta.file_type().is_file() {
        return Err("InvalidInput".into());
    }
    let words_key = fleetd_infra::crypto::sha256_hex(words.join("\0").as_bytes());
    let key = (path.to_path_buf(), max, words_key);
    let (lstamp, lsettled) = transcript_stamp(&lmeta);
    if lsettled {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        if let Some(entry) = guard.walled_notifs.get_mut(&key) {
            if entry.stamp == lstamp {
                entry.tick = tick;
                return Ok(entry.entries.clone());
            }
        }
    }
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(kind)?;
    let meta = file.metadata().map_err(kind)?;
    if !meta.is_file() {
        return Err("InvalidInput".into());
    }
    let (stamp, settled) = transcript_stamp(&meta);
    let existing = {
        let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.walled_notifs.get_mut(&key).map(|entry| {
            entry.tick = tick;
            entry.clone()
        })
    };
    if let Some(entry) = existing {
        if entry.stamp == stamp {
            let ok = settled
                || (verify_probe_at(&file, entry.window_start, &entry.head_probe)
                    && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe));
            if ok {
                return Ok(entry.entries);
            }
        } else if !entry.widened
            && entry.stamp.dev == stamp.dev
            && entry.stamp.ino == stamp.ino
            && stamp.len > entry.stamp.len
            && entry.cursor_offset <= stamp.len
            && stamp.len - entry.cursor_offset < max
            && verify_tail_probe(&file, entry.cursor_offset, &entry.tail_probe)
        {
            if let Ok(stream_file) = file.try_clone() {
                if let Ok((delta_rows, new_offset)) = stream_rows_with_offsets(stream_file, entry.cursor_offset, "<task-notification>", false) {
                    let new_begin = stamp.len.saturating_sub(max);
                    let mut merged: Vec<CachedNotif> = entry
                        .entries
                        .into_iter()
                        .filter(|e| new_begin == 0 || e.line_start > new_begin)
                        .collect();
                    merged.extend(parse_walled_notifs(delta_rows, words));
                    let tail_len = TRANSCRIPT_PROBE_BYTES.min(new_offset as usize);
                    let head_len = TRANSCRIPT_PROBE_BYTES.min((stamp.len - new_begin) as usize);
                    let head_probe = if new_begin == entry.window_start && entry.head_probe.len() == head_len {
                        Some(entry.head_probe)
                    } else {
                        read_probe_at(&file, new_begin, head_len)
                    };
                    let tail_probe = read_probe_at(&file, new_offset - tail_len as u64, tail_len);
                    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if merged.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
                        if let (Some(head_probe), Some(tail_probe)) = (head_probe, tail_probe) {
                            let tick = guard.next_tick();
                            guard.walled_notifs.insert(key, CachedWalledNotifs {
                                tick,
                                stamp,
                                window_start: new_begin,
                                head_probe,
                                cursor_offset: new_offset,
                                tail_probe,
                                widened: false,
                                entries: merged.clone(),
                            });
                        } else {
                            guard.walled_notifs.remove(&key);
                        }
                    } else {
                        guard.walled_notifs.remove(&key);
                    }
                    return Ok(merged);
                }
            }
        }
    }
    let scan = full_tail_scan(file, stamp.len, max, "<task-notification>")?;
    let entries = parse_walled_notifs(scan.rows, words);
    let mut guard = transcript_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() <= TRANSCRIPT_CACHE_MAX_NOTIFS_PER_FILE {
        let tick = guard.next_tick();
        if !guard.walled_notifs.contains_key(&key) && guard.walled_notifs.len() >= TRANSCRIPT_CACHE_MAX_ENTRIES {
            if let Some(oldest) = guard.walled_notifs.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) {
                guard.walled_notifs.remove(&oldest);
            }
        }
        guard.walled_notifs.insert(key, CachedWalledNotifs {
            tick,
            stamp,
            window_start: scan.window_start,
            head_probe: scan.head_probe,
            cursor_offset: scan.cursor_offset,
            tail_probe: scan.tail_probe,
            widened: scan.widened,
            entries: entries.clone(),
        });
    } else {
        guard.walled_notifs.remove(&key);
    }
    Ok(entries)
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_reset_said_handles_casefold_unicode() {
        let s = Settings::empty();
        let text = format!("{} resets 5am (UTC)", "İ".repeat(20));
        let _ = reset_said(&s, &text, 1_700_000_000.0);
    }

    #[test]
    fn audit16_session_files_rejects_traversal_session() {
        let home = std::env::temp_dir().join(format!("g5autoswitch-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("projects/p1")).unwrap();
        std::fs::write(home.join("outside.jsonl"), "{}\n").unwrap();
        let got = Pass::session_files(&home, "../../outside", true);
        let _ = std::fs::remove_dir_all(&home);
        assert!(got.is_empty(), "session_files must reject traversal session, got {got:?}");
    }

    #[test]
    fn audit18_autoswitch_flush_refuses_corrupt_state_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-autoswitch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let s = Settings::empty();
        let state_path = dir.join(".state").join(s.text("autoswitch.state_file"));
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        let mut pass = Pass::new(&dir, s, &NoDoors, 1_700_000_000.0, false);
        pass.set("probe", json!(1));
        let mut lines = Vec::new();
        pass.flush(&mut lines);

        let after = std::fs::read_to_string(&state_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(after, "{corrupt-autoswitch", "autoswitch::Pass::flush must not overwrite corrupt state file");
        assert!(
            lines.iter().any(|l| l.contains("NOT written")),
            "autoswitch::Pass::flush must report NOT written on corrupt state, got: {lines:?}"
        );
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn tail_rows_rejects_non_regular_file() {
        let res = Pass::tail_rows(Path::new("/dev/null"), 1024, "needle", None);
        assert!(res.is_err(), "tail_rows must refuse non-regular file /dev/null");
    }

    /// A last row longer than the tail is still the newest row: it is read whole, never dropped.
    #[test]
    fn tail_rows_reads_a_last_row_longer_than_the_tail() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let body = "x".repeat(2 << 20);
        let head = json!({"type": "user", "text": "hello"});
        let row = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": body}});
        let text = format!("{head}\n{row}\n");
        std::fs::write(&path, &text).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None);
        let _ = std::fs::remove_dir_all(&dir);
        let (rows, cursor, problem) = got.unwrap();
        assert_eq!(rows.len(), 1, "the last row past the 1 MiB tail must be read whole, not dropped");
        assert_eq!(rows[0]["message"]["content"].as_str().map(str::len), Some(2 << 20));
        assert_eq!(cursor["offset"].as_u64(), Some(text.len() as u64));
        assert!(problem.is_none(), "nothing was skipped: {problem:?}");
    }

    /// A row still being written, longer than the tail: nothing is returned yet, the cursor stays at its start, and
    /// once it is complete the next pass reads it whole.
    #[test]
    fn tail_rows_resumes_a_long_row_after_it_completes() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let head = format!("{}\n", json!({"type": "user", "text": "hello"}));
        let row = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "y".repeat(2 << 20)}}).to_string();
        std::fs::write(&path, format!("{head}{row}")).unwrap();
        let (rows, cursor, _) = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None).unwrap();
        assert!(rows.is_empty(), "an unterminated row is not read yet");
        assert_eq!(cursor["offset"].as_u64(), Some(head.len() as u64), "the cursor stays at the row's start, not the file's end");
        std::fs::write(&path, format!("{head}{row}\n")).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        let _ = std::fs::remove_dir_all(&dir);
        let (rows, cursor, _) = got.unwrap();
        assert_eq!(rows.len(), 1, "the completed row must be read whole on the next pass");
        assert_eq!(rows[0]["message"]["content"].as_str().map(str::len), Some(2 << 20));
        assert_eq!(cursor["offset"].as_u64(), Some((head.len() + row.len() + 1) as u64));
    }

    /// A cursor a few MiB behind still reaches a refusal at the file's end in ONE pass: the read runs on to EOF.
    #[test]
    fn tail_rows_catches_up_from_a_cursor_behind_to_a_refusal_at_the_end() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-catchup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let filler = format!("{}\n", json!({"type": "user", "text": "f".repeat(1000)}));
        let mut text = String::new();
        while text.len() < 5 << 20 {
            text.push_str(&filler);
        }
        let at = text.len() as u64; // a line boundary about 5 MiB in
        while text.len() < 10 << 20 {
            text.push_str(&filler);
        }
        let refusal = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "weekly limit"}});
        text.push_str(&format!("{refusal}\n"));
        std::fs::write(&path, &text).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let cursor = json!({"dev": meta.dev(), "ino": meta.ino(), "offset": at});
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        let _ = std::fs::remove_dir_all(&dir);
        let got = got.unwrap();
        assert_eq!(got.0.len(), 1, "the refusal at the end is found in one pass, not 1 MiB at a time");
        assert_eq!(got.1["offset"].as_u64(), Some(text.len() as u64));
    }

    /// One row past the line bound is skipped, not blinding: the refusal behind it is found, and the next pass reads
    /// nothing behind the cursor again.
    #[test]
    fn tail_rows_reads_behind_a_line_past_the_line_bound() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-beyond-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let huge = format!("{}\n", json!({"type": "user", "text": "z".repeat(fleetd_infra::lines::LINE_MAX_BYTES + (1 << 20))}));
        let refusal = format!("{}\n", json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "weekly limit"}}));
        std::fs::write(&path, format!("{huge}{refusal}")).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let cursor = json!({"dev": meta.dev(), "ino": meta.ino(), "offset": 0});
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        assert!(got.is_ok(), "one huge row must not blind the session: {got:?}");
        let got = got.unwrap();
        assert_eq!(got.0.len(), 1, "the refusal behind the huge row is found");
        let next = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&got.1)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(next.0.is_empty(), "the next pass reads nothing behind the cursor again");
    }

    /// A last row past the line bound is skipped and named, never an endless error: the cursor moves past it, and the
    /// next pass is clean.
    #[test]
    fn tail_rows_skips_a_last_line_past_the_line_bound() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let huge = format!("{}\n", json!({"type": "user", "text": "z".repeat(fleetd_infra::lines::LINE_MAX_BYTES + (1 << 20))}));
        std::fs::write(&path, &huge).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None);
        assert!(got.is_ok(), "one huge row must not blind the session: {got:?}");
        let (rows, cursor, problem) = got.unwrap();
        assert!(rows.is_empty());
        assert_eq!(cursor["offset"].as_u64(), Some(huge.len() as u64), "the cursor moves past the skipped row");
        let problem = problem.expect("the skipped row is named once");
        assert!(problem.contains("ledger_line_max_bytes"), "the problem names the bound: {problem}");
        let next = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(next.0.is_empty());
        assert!(next.2.is_none(), "the next pass does not repeat the problem: {:?}", next.2);
    }

    /// The front binds duty 2's doors; one that binds none answers so and runs no pass (no stand-in that refuses each effect).
    #[test]
    fn serve_with_no_doors_bound_refuses_and_runs_nothing() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-unbound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sources = crate::board::Sources::default();
        let caller = crate::Caller { principal: "fleetd".into(), seat: None, name: Some("test".into()), capabilities: Vec::new() };
        let verb = Verb { state_root: &dir, caller, stdin: None, now: 1_700_000_000.0, sources: &sources, deadline: None };
        let ans = serve(&verb, &["--dry-run".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ans.rc, 1, "{ans:?}");
        assert!(ans.notes.iter().chain(&ans.lines).any(|l| l.contains("seat doors are not bound to this front")), "{ans:?}");
    }

    #[test]
    fn serve_does_not_panic_on_huge_answer_s() {
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-autoswitch-serve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({
            "autoswitch.answer_s": 1e30,
            "autoswitch.agy_enabled": false,
            "accounts.fleet_home_path": ""
        });
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        // The served verb waits for its worker; the lock returns it before it reads account state.
        let state = dir.join(".state");
        std::fs::create_dir(&state).unwrap();
        let lock = state.join("autoswitch.lock.lock");
        let held = LockGuard::try_exclusive(&lock).unwrap();
        let sources = crate::board::Sources { autoswitch: Some(Arc::new(NoDoors)), ..crate::board::Sources::default() };
        let caller = crate::Caller {
            principal: "fleetd".into(),
            seat: None,
            name: Some("test".into()),
            capabilities: Vec::new(),
        };
        let verb = Verb {
            state_root: &dir,
            caller,
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let ans = serve(&verb, &[]);
        assert_eq!(ans.rc, 0);
        assert!(ans.lines.iter().any(|line| line.contains("another pass holds the lock")));
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH: the question stood from 22 s to 54 s after the move and one look fell in it 9 s in, the next as it ended.
    /// Looks come at most a quarter of the time since the move apart, never under a quarter of the setting nor over it.
    #[test]
    fn the_first_looks_after_a_move_come_closer_together() {
        let (mut at, mut looks) = (0.0, Vec::new());
        while at < 300.0 {
            at += follow_wait(at, 20.0);
            looks.push(at);
        }
        assert!(looks.iter().filter(|t| (22.0..54.0).contains(*t)).count() >= 4, "{looks:?}");
        assert!(looks.len() < 25, "{looks:?}");
        assert_eq!((follow_wait(0.0, 20.0), follow_wait(80.0, 20.0), follow_wait(f64::MAX, 20.0)), (5.0, 20.0, 20.0));
    }

    #[test]
    fn follow_questions_exits_without_sleeping_when_no_recent_move_happened() {
        let dir = std::env::temp_dir().join(format!("g5-follow-nomove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home_a = dir.join("homes/a");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&home_a).unwrap();
        let alias = dir.join("fleet-home");
        std::os::unix::fs::symlink(&home_a, &alias).unwrap();
        let status = std::process::Command::new("touch").args(["-h", "-d", "@1000000000"]).arg(&alias).status().unwrap();
        assert!(status.success());
        std::fs::write(
            root.join(crate::settings::OVERRIDES),
            serde_json::to_string(&json!({
                "accounts.fleet_home_path": alias.display().to_string(),
                "autoswitch.account_question_follow_s": 60,
                "autoswitch.account_question_follow_every_s": 30,
            })).unwrap(),
        ).unwrap();
        let kicker = Arc::new(Kicker::new());
        let (done_tx, done_rx) = mpsc::channel();
        let (k2, r2) = (Arc::clone(&kicker), root.clone());
        let handle = std::thread::spawn(move || {
            k2.follow_questions(&r2, &NoDoors, 0, None);
            let _ = done_tx.send(());
        });
        let finished = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
        kicker.stop();
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(finished, "follow_questions must exit immediately without sleeping when no move happened in the follow window");
    }
}

#[cfg(test)]
mod unreadable_state_warning_tests {
    use super::*;

    /// A seams fake capturing every `say` row so the teeth can count posts.
    #[derive(Default)]
    struct Spy {
        rows: Mutex<Vec<String>>,
    }
    impl Seams for Spy {
        fn say(&self, _room: &str, text: &str, _dm: Option<&str>, _key: Option<&str>) -> Result<(), String> {
            self.rows.lock().unwrap_or_else(|e| e.into_inner()).push(text.to_owned());
            Ok(())
        }
    }

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("g5-unreadable-warn-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let s = Settings::empty();
        let state_path = dir.join(".state").join(s.text("autoswitch.state_file"));
        let marker = dir.join(".state").join(format!("{}.unreadable-warned", s.text("autoswitch.state_file")));
        (dir, state_path, marker)
    }

    fn pass_at<'a>(dir: &Path, spy: &'a Spy, dry: bool) -> Pass<'a> {
        Pass::new(dir, Settings::empty(), spy, 1_700_000_000.0, dry)
    }

    #[test]
    fn unreadable_state_posts_once_per_stretch_and_rearms_on_a_good_read() {
        let (dir, state_path, marker) = fixture("latch");
        let spy = Spy::default();
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        // Three unreadable passes: one row, posted on the first only; the latch marker is written once.
        for stretch in 0..3 {
            let pass = pass_at(&dir, &spy, false);
            let mut lines = Vec::new();
            pass.warn_unreadable_state(&mut lines);
            assert_eq!(spy.rows.lock().unwrap().len(), 1, "pass {stretch} of the unreadable stretch must not post again");
            assert!(marker.exists(), "the latch marker must be written outside the unreadable state file");
        }
        let row = spy.rows.lock().unwrap()[0].clone();
        assert!(row.contains("does not read"), "the row must say the state file does not read: {row}");
        assert!(row.contains("headroom and login pages are suppressed"), "the row must name what is suppressed: {row}");
        assert!(row.contains(&state_path.display().to_string()), "the row must name the state file path: {row}");

        // One good read re-arms: the marker is cleared and nothing posts.
        std::fs::write(&state_path, "{}").unwrap();
        let pass = pass_at(&dir, &spy, false);
        assert!(pass.state_readable, "a valid state file must read");
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert!(!marker.exists(), "a good read must clear the latch marker");
        assert_eq!(spy.rows.lock().unwrap().len(), 1, "a good read posts nothing");

        // Corrupt again: the warning fires once more.
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();
        let pass = pass_at(&dir, &spy, false);
        assert!(!pass.state_readable, "a corrupt state file must not read");
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert_eq!(spy.rows.lock().unwrap().len(), 2, "a new unreadable stretch after a good read must post again");
        assert!(marker.exists(), "the latch must be written again for the new stretch");
        assert!(lines.iter().any(|l| l.contains("state unreadable warning: posted")), "the pass lines must carry the post: {lines:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_posts_nothing_and_writes_no_marker() {
        let (dir, state_path, marker) = fixture("dry");
        let spy = Spy::default();
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        let pass = pass_at(&dir, &spy, true);
        assert!(!pass.state_readable);
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert!(spy.rows.lock().unwrap().is_empty(), "a dry run must post no row");
        assert!(!marker.exists(), "a dry run must write no marker");
        assert!(lines.is_empty(), "a dry run must say nothing: {lines:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn part13ac_autoswitch_last_word_and_walled_agents_cache_cuts_repeat_and_append_rchar() {
        use std::io::Write as _;
        use std::time::SystemTime;

        let dir = std::env::temp_dir().join(format!("g5-autoswitch-p13ac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("home").join("projects").join("proj-a");
        std::fs::create_dir_all(&proj).unwrap();
        let session = "sess-p13ac";
        let transcript = proj.join(format!("{session}.jsonl"));

        // Build a ~9 MiB transcript (> 8 MiB resume_tail_bytes and > 1 MiB refusal_tail_bytes)
        // with an early walled agent notification inside the 8 MiB tail and a latest assistant refusal.
        let mut buf = String::with_capacity(9_600_000);
        let pad = "p".repeat(16_000);
        for i in 0..120 {
            let line = json!({"type": "user", "timestamp": "2026-12-20T05:00:00Z", "message": {"role": "user", "content": format!("early-{i}-{pad}")}}).to_string();
            buf.push_str(&line);
            buf.push('\n');
        }
        // Inside the 8 MiB tail (at ~2 MiB offset, ~7.5 MiB from EOF): a failed subagent task notification.
        let notif1 = json!({
            "type": "queue-operation",
            "timestamp": "2026-12-20T05:50:00Z",
            "content": "<task-notification><task-id>agent-1</task-id><status>failed</status><summary>Agent \"worker-a\" failed: You've hit your weekly limit</summary></task-notification>"
        }).to_string();
        buf.push_str(&notif1);
        buf.push('\n');
        for i in 0..450 {
            let line = json!({"type": "assistant", "timestamp": "2026-12-20T05:55:00Z", "message": {"role": "assistant", "content": format!("mid-{i}-{pad}")}}).to_string();
            buf.push_str(&line);
            buf.push('\n');
        }
        let ref1 = json!({
            "type": "assistant",
            "uuid": "ref-1",
            "isApiErrorMessage": true,
            "error": "rate_limit",
            "timestamp": "2026-12-20T05:58:00Z",
            "message": {"role": "assistant", "content": "You've hit your weekly limit"}
        }).to_string();
        buf.push_str(&ref1);
        buf.push('\n');
        std::fs::write(&transcript, &buf).unwrap();
        assert!(buf.len() > 8_500_000, "fixture must exceed 8 MiB resume_tail_bytes: {}", buf.len());
        let old_t = SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::File::options().write(true).open(&transcript).unwrap().set_modified(old_t).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let spy = Spy::default();
        let pass = Pass::new(&dir, Settings::empty(), &spy, now, false);
        let paths = vec![transcript.clone()];

        // Cold read populates caches and returns exact answers.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let cold_walled = pass.walled_at(&dir.join("home"), session);
        let cold_agents = pass.walled_agents(&paths);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert_eq!(cold_walled.as_ref().map(|(id, _)| id.as_str()), Some("ref-1"));
        assert_eq!(cold_agents, vec![("agent-1".to_owned(), Some("worker-a".to_owned()))]);
        assert!(cold_rchar >= 8_000_000, "cold pass must read ~9 MiB tail, got {cold_rchar}");

        // 5 warm repeats (unchanged settled file) must hit stat cache (< 256 KiB total vs ~45 MiB uncached).
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..5 {
            assert_eq!(pass.walled_at(&dir.join("home"), session), cold_walled);
            assert!(!pass.went_on(&dir.join("home"), session));
            assert_eq!(pass.walled_agents(&paths), cold_agents);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r1);
        assert!(
            warm_rchar < 256 * 1024,
            "5 warm repeats of walled_at + went_on + walled_agents must read < 256 KiB, got {warm_rchar} B"
        );

        // Append a small 4 KiB delta with a second failed subagent and a new non-error assistant reply:
        // incremental append read must stay < 256 KiB (not re-read 9 MiB) and reflect both updates!
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            let notif2 = json!({
                "type": "queue-operation",
                "timestamp": "2026-12-20T05:59:00Z",
                "content": "<task-notification><task-id>agent-2</task-id><status>failed</status><summary>Agent \"worker-b\" failed: You've hit your weekly limit</summary></task-notification>"
            }).to_string();
            let ok2 = json!({
                "type": "assistant",
                "uuid": "ok-2",
                "timestamp": "2026-12-20T05:59:30Z",
                "message": {"role": "assistant", "content": "continuing work"}
            }).to_string();
            writeln!(f, "{notif2}").unwrap();
            writeln!(f, "{ok2}").unwrap();
        }
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        assert!(pass.went_on(&dir.join("home"), session), "new assistant reply must mark went_on=true");
        assert_eq!(pass.walled_at(&dir.join("home"), session), None, "new assistant reply must clear walled_at");
        let after_append_agents = pass.walled_agents(&paths);
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r2);
        assert_eq!(
            after_append_agents,
            vec![
                ("agent-1".to_owned(), Some("worker-a".to_owned())),
                ("agent-2".to_owned(), Some("worker-b".to_owned())),
            ]
        );
        assert!(
            append_rchar < 256 * 1024,
            "small append to 9 MiB transcript must read < 256 KiB incrementally, got {append_rchar} B"
        );

        // Truncate/rewrite invalidates cache cleanly.
        let ref2 = json!({
            "type": "assistant",
            "uuid": "ref-2",
            "isApiErrorMessage": true,
            "error": "rate_limit",
            "timestamp": "2026-12-20T05:59:50Z",
            "message": {"role": "assistant", "content": "You've hit your weekly limit"}
        }).to_string();
        std::fs::write(&transcript, format!("{ref2}\n")).unwrap();
        assert_eq!(pass.walled_at(&dir.join("home"), session).as_ref().map(|(id, _)| id.as_str()), Some("ref-2"));
        assert!(pass.walled_agents(&paths).is_empty(), "truncated file must drop old notifications");

        // Symlinked transcript fails closed.
        let link = proj.join("sess-link.jsonl");
        std::os::unix::fs::symlink(&transcript, &link).unwrap();
        assert_eq!(pass.walled_at(&dir.join("home"), "sess-link"), None);
        assert!(pass.walled_agents(&[link]).is_empty());

        // Bounded caches registered in fleetd_infra::heap.
        let reg = fleetd_infra::heap::registered();
        assert!(
            reg.iter().any(|r| r.owner == "planner.autoswitch.transcript_tail"),
            "autoswitch transcript tail cache must be registered in fleetd_infra::heap"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slice38_autoswitch_pass_shares_census_records_and_retains_off_home_refusal_cursors() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let base = std::env::temp_dir().join(format!("g5-as-s38-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("_global");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let (home_a, home_b, home_c) = (base.join("a"), base.join("b"), base.join("c"));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        for (h, em) in [(&home_a, "a@example.invalid"), (&home_b, "b@example.invalid")] {
            std::fs::create_dir_all(h.join("projects/p")).unwrap();
            std::fs::write(h.join(".claude.json"), json!({"oauthAccount":{"emailAddress":em}}).to_string()).unwrap();
            std::fs::write(h.join(".credentials.json"), json!({"claudeAiOauth":{"accessToken":"t","expiresAt":(now+3600.0)*1e3}}).to_string()).unwrap();
        }
        std::fs::create_dir_all(&home_c).unwrap();
        std::os::unix::fs::symlink(home_b.join("projects"), home_c.join("projects")).unwrap();
        let alias = base.join("fleet-home");
        std::os::unix::fs::symlink(&home_a, &alias).unwrap();
        let (ra, rb) = (std::fs::canonicalize(&home_a).unwrap(), std::fs::canonicalize(&home_b).unwrap());
        std::fs::write(root.join(".state/autoswitch.json"), json!({"fleet_target": ra.display().to_string()}).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({"accounts.fleet_home_path": alias.display().to_string(), "planner.usage_record": base.join("u.json").display().to_string(), "autoswitch.agy_seats": []}).to_string()).unwrap();
        std::fs::write(base.join("u.json"), json!({"accounts":{"a@example.invalid":{"percent":20.0,"session_percent":10.0,"at":now},"b@example.invalid":{"percent":25.0,"session_percent":10.0,"at":now}}}).to_string()).unwrap();

        let tx_b = home_b.join("projects/p/sess-off.jsonl");
        let pad = "q".repeat(8_000);
        let big: String = (0..260).map(|i| format!("{}\n", json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}))).collect();
        std::fs::write(&tx_b, &big).unwrap();

        struct S { cn: AtomicUsize, rn: AtomicUsize, p: Vec<Proc>, r: Vec<(String, Value)>, a: Vec<HostAccount> }
        impl Seams for S {
            fn host_accounts(&self) -> Result<Vec<HostAccount>, String> { Ok(self.a.clone()) }
            fn census(&self) -> Result<Vec<Proc>, String> { self.cn.fetch_add(1, Ordering::SeqCst); Ok(self.p.clone()) }
            fn census_with_gap(&self) -> Result<(Vec<Proc>, Option<String>), String> { self.cn.fetch_add(1, Ordering::SeqCst); Ok((self.p.clone(), None)) }
            fn records(&self) -> Result<Vec<(String, Value)>, String> { self.rn.fetch_add(1, Ordering::SeqCst); Ok(self.r.clone()) }
            fn pane(&self, _: &str) -> Result<Option<DialogPane>, String> { Ok(None) }
            fn held(&self, _: &str) -> Result<Option<String>, String> { Ok(None) }
        }
        let seams = S {
            cn: AtomicUsize::new(0), rn: AtomicUsize::new(0),
            p: vec![
                Proc { claude: true, child: false, headless: false, seat: Some("seat-a".into()), home: Some(ra.display().to_string()), session: Some("s-on".into()) },
                Proc { claude: true, child: false, headless: false, seat: Some("seat-b".into()), home: Some(rb.display().to_string()), session: Some("sess-off".into()) },
            ],
            r: vec![
                ("seat-a".into(), json!({"harness":"claude-native","config_home":alias.display().to_string()})),
                ("seat-b".into(), json!({"harness":"claude-native","config_home":rb.display().to_string()})),
            ],
            a: vec![HostAccount { id: "a".into(), email: "a@example.invalid".into(), home: ra.display().to_string(), ..HostAccount::default() }],
        };

        let mut pass = Pass::new(&root, Settings::load(&root).unwrap(), &seams, now, false);
        let _ = pass.claude(None, None);
        pass.flush(&mut Vec::new());
        assert_eq!(seams.cn.load(Ordering::SeqCst), 1, "steady-state pass must walk census once");
        assert_eq!(seams.rn.load(Ordering::SeqCst), 1, "steady-state pass must read records once");

        let later = now + 1200.0;
        let mut p2 = Pass::new(&root, Settings::load(&root).unwrap(), &seams, later, false);
        let _ = p2.session_refusals(&ra, &BTreeMap::new(), later - 600.0, &mut Vec::new());
        writeln!(std::fs::OpenOptions::new().append(true).open(&tx_b).unwrap(), "{}", json!({"type":"assistant","timestamp":"2026-12-20T05:10:00Z","message":{"role":"assistant","content":"ok"}})).unwrap();
        let off = BTreeMap::from([("sess-off".into(), Some("seat-b".into()))]);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let _ = p2.session_refusals(&home_c, &off, later - 600.0, &mut Vec::new());
        let dr = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(dr < 64 * 1024, "rotated off-home symlinked read must resume cursor (< 64 KiB), got {dr} B");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: stuck: uncached read_doc_with re-reads autoswitch.json on every planner-resident and capacity-board round
    #[test]
    fn lane_cuts_with_caches_settled_autoswitch_state() {
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let root = std::env::temp_dir().join(format!("g5-asw-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let settings = Settings::load(&root).unwrap();
        let path = state_path(&root, &settings);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = json!({
            pace::TRIM_KEY: {"seat-a": {"lanes": 2, "until": 2_000_000_000.0}},
            "dialog_stuck": {"seat-a": {"why": "ok"}},
            "pad": "a".repeat(32 * 1024),
        });
        std::fs::write(&path, body.to_string()).unwrap();

        assert_eq!(lane_cuts_with(&root, &settings, 1_900_000_000.0).unwrap().get("seat-a").map(|v| v.0), Some(2));
        assert!(dialog_debt(&root).unwrap().contains_key("seat-a"));
        let before = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert_eq!(lane_cuts_with(&root, &settings, 1_900_000_000.0).unwrap().get("seat-a").map(|v| v.0), Some(2));
        }
        let read_b = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(before);
        assert!(read_b < 4096, "20 warm lane_cuts_with calls on settled 32 KiB autoswitch.json must hit filecache (< 4 KiB), read {read_b} B");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: Pass::set marking unchanged keys dirty rewrites autoswitch.json and wakes planner-resident
    #[test]
    fn pass_set_unchanged_value_does_not_dirty_or_rewrite_state_file() {
        use std::os::unix::fs::MetadataExt;
        struct EmptySeams;
        impl Seams for EmptySeams {
            fn host_accounts(&self) -> Result<Vec<HostAccount>, String> { Ok(Vec::new()) }
            fn census(&self) -> Result<Vec<Proc>, String> { Ok(Vec::new()) }
            fn records(&self) -> Result<Vec<(String, Value)>, String> { Ok(Vec::new()) }
            fn pane(&self, _: &str) -> Result<Option<DialogPane>, String> { Ok(None) }
            fn held(&self, _: &str) -> Result<Option<String>, String> { Ok(None) }
        }
        let dir = std::env::temp_dir().join(format!("g5-asw-nodirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Settings::load(&dir).unwrap();
        let state_file = state_path(&dir, &cfg);
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, json!({"target": "acct-a"}).to_string()).unwrap();
        let ino_before = std::fs::metadata(&state_file).unwrap().ino();

        let mut pass = Pass::new(&dir, cfg, &EmptySeams, 1_750_000_000.0, false);
        pass.set("target", json!("acct-a"));
        let mut lines = Vec::new();
        pass.flush(&mut lines);
        assert_eq!(std::fs::metadata(&state_file).unwrap().ino(), ino_before, "unchanged Pass::set must not rewrite autoswitch.json");

        pass.set("target", json!("acct-b"));
        pass.flush(&mut lines);
        let after: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(after["target"], json!("acct-b"), "changed Pass::set must persist new value");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_packed_transcript_and_subagent_are_read_by_autoswitch() {
        let root = std::env::temp_dir().join(format!("g5-asw-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let subs = root.join("projects/-w/sess-1/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let parent_packed = root.join("projects/-w/sess-1.jsonl.zst");
        let sub_packed = subs.join("agent-h1.jsonl.zst");
        let parent_plain = format!(
            "{}\n{}\n",
            json!({"type": "user", "timestamp": "2026-12-20T10:00:00Z", "message": {"role": "user", "content": "<task-notification><task-id>h1</task-id><status>failed</status><summary>You've hit your 5-hour limit · resets 5pm (UTC)</summary></task-notification>"}}),
            json!({"type": "assistant", "isApiErrorMessage": true, "timestamp": "2026-12-20T10:00:05Z", "message": {"content": [{"type": "text", "text": "You've hit your 5-hour limit"}]}})
        );
        let sub_plain = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-20T10:05:00Z", "isApiErrorMessage": false, "message": {"role": "assistant", "content": [{"type": "text", "text": "back online"}]}}));
        std::fs::write(&parent_packed, fleetd_infra::transcript::stored_frame(parent_plain.as_bytes())).unwrap();
        std::fs::write(&sub_packed, fleetd_infra::transcript::stored_frame(sub_plain.as_bytes())).unwrap();

        let files = Pass::session_files(&root, "sess-1", true);
        assert!(files.contains(&parent_packed) && files.contains(&sub_packed), "missed packed: {files:?}");
        let (rows, cursor, _) = Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", None).unwrap();
        assert_eq!((rows.len(), cursor["offset"].as_u64()), (1, Some(parent_plain.len() as u64)));
        assert!(Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", Some(&cursor)).unwrap().0.is_empty());

        let words = vec!["5-hour limit".to_owned()];
        let notifs = cached_walled_notifs(&parent_packed, 65_536, &words).unwrap();
        assert_eq!(notifs.len(), 1);
        assert!(notifs[0].walled && notifs[0].id == "h1");

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T10:10:00Z").unwrap().as_unix_f64();
        let s = Settings::empty();
        assert!(helpers::ended(&s, now, std::slice::from_ref(&parent_packed), &|_, _| false).is_empty());
        std::fs::remove_file(&sub_packed).unwrap();
        let ended = helpers::ended(&s, now, std::slice::from_ref(&parent_packed), &|_, _| false);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, "h1");

        std::fs::write(&parent_packed, b"not-zstd").unwrap();
        assert!(Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", None).is_err());
        assert!(cached_walled_notifs(&parent_packed, 65_536, &words).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: dry-run session_refusals re-reads the entire unread transcript delta since the last 5-minute flush on every call
    #[test]
    fn dry_run_session_refusals_caches_appended_delta_without_rereading() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-asw-refcache-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home = dir.join("home");
        let proj = home.join("projects/-w");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let tx = proj.join("sess-dry.jsonl");
        let pad = "p".repeat(8000);
        let mut buf = String::with_capacity(2_200_000);
        for i in 0..250 {
            buf.push_str(&json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}).to_string());
            buf.push('\n');
        }
        buf.push_str(&json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-1","timestamp":"2026-12-20T05:50:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}}).to_string());
        buf.push('\n');
        std::fs::write(&tx, &buf).unwrap();
        let meta = std::fs::metadata(&tx).unwrap();
        let key = std::fs::canonicalize(&tx).unwrap().display().to_string();
        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let state = json!({"refusal_transcript_offsets": {key: {"dev": meta.dev(), "ino": meta.ino(), "offset": 0, "at": now - 60.0}}});
        std::fs::write(root.join(".state/autoswitch.json"), state.to_string()).unwrap();

        let s = Settings::load(&root).unwrap();
        let sessions = BTreeMap::from([("sess-dry".to_owned(), Some("seat-a".to_owned()))]);
        let mut p1 = Pass::new(&root, s.clone(), &NoDoors, now, true);
        let got1 = p1.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(got1.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-1"]);

        // Append a tiny delta (new refusal) while autoswitch.json still holds offset=0.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tx).unwrap();
        writeln!(f, "{}", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-2","timestamp":"2026-12-20T05:55:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}})).unwrap();
        drop(f);

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..3 {
            let mut pd = Pass::new(&root, s.clone(), &NoDoors, now, true);
            let got = pd.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
            assert_eq!(got.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-1", "ref-2"]);
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(delta < 64 * 1024, "3 dry-run session_refusals must reuse in-memory refusal cursor (< 64 KiB), read {delta} B");

        // Truncation/rewrite must fail closed and drop old cached refusals.
        std::fs::write(&tx, format!("{}\n", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-3","timestamp":"2026-12-20T05:58:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}}))).unwrap();
        let mut pt = Pass::new(&root, s, &NoDoors, now, true);
        let got_trunc = pt.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(got_trunc.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: autoswitch-pass streams every active main transcript twice per pass (session_refusals then helpers::tell cached_walled_notifs)
    #[test]
    fn session_refusals_fuses_walled_notifs_delta_in_single_pass() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-asw-fuse-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home = dir.join("home");
        let proj = home.join("projects/-w");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let tx = proj.join("sess-fuse.jsonl");
        let seed = json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":"start"}}).to_string();
        std::fs::write(&tx, format!("{seed}\n")).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let s = Settings::load(&root).unwrap();
        let resume_max = s.number("autoswitch.resume_tail_bytes").unwrap_or(8_388_608.0) as u64;
        let helper_words: Vec<String> = helpers::HELPER_REFUSAL_WORDS.iter().map(|s| (*s).to_owned()).collect();
        let sessions = BTreeMap::from([("sess-fuse".to_owned(), Some("seat-a".to_owned()))]);

        // Pass 1 (warm both refusal cursor and walled_notifs cache at seed EOF).
        let mut p1 = Pass::new(&root, s.clone(), &NoDoors, now, false);
        assert!(p1.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new()).is_empty());
        assert!(cached_walled_notifs(&tx, resume_max, &helper_words).unwrap().is_empty());
        p1.flush(&mut Vec::new());

        // Append ~1.5 MiB + a failed-on-limit task-notification + a refusal.
        let pad = "d".repeat(8000);
        let mut f = std::fs::OpenOptions::new().append(true).open(&tx).unwrap();
        for i in 0..180 {
            writeln!(f, "{}", json!({"type":"user","timestamp":"2026-12-20T05:40:00Z","message":{"role":"user","content":format!("{i}-{pad}")}})).unwrap();
        }
        writeln!(f, "{}", json!({"type":"user","timestamp":"2026-12-20T05:50:00Z","message":{"role":"user","content":"<task-notification><task-id>h-fuse</task-id><status>failed</status><summary>You've hit your weekly limit</summary></task-notification>"}})).unwrap();
        writeln!(f, "{}", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-fuse","timestamp":"2026-12-20T05:51:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}})).unwrap();
        drop(f);

        // Pass 2: session_refusals streams the 1.5 MiB delta ONCE and must fuse walled_notifs update.
        let mut p2 = Pass::new(&root, s, &NoDoors, now, false);
        let refs = p2.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(refs.len(), 1);

        let mark = fleetd_infra::proc::thread_read_mark();
        let notifs = cached_walled_notifs(&tx, resume_max, &helper_words).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(notifs.iter().any(|n| n.id == "h-fuse" && n.walled), "fused cache must hold new notif: {notifs:?}");
        assert!(delta < 32 * 1024, "cached_walled_notifs after fused session_refusals must not re-stream 1.5 MiB delta (< 32 KiB), read {delta} B");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: email_of reads 300 KiB .claude.json uncached up to 10 times per autoswitch pass
    #[test]
    fn email_of_caches_settled_claude_json() {
        let dir = std::env::temp_dir().join(format!("g5-asw-email-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cj = dir.join(".claude.json");
        let doc = json!({"oauthAccount": {"emailAddress": "User@Example.Invalid"}, "pad": "x".repeat(300_000)});
        std::fs::write(&cj, doc.to_string()).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("user@example.invalid"));
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("user@example.invalid"));
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(delta < 4096, "20 warm email_of calls on settled 300 KiB .claude.json must hit cache (< 4 KiB), read {delta} B");

        // Invalidation on content/size change.
        std::fs::write(&cj, json!({"oauthAccount": {"emailAddress": "other@example.invalid"}}).to_string()).unwrap();
        assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("other@example.invalid"));

        // Symlink fails closed.
        let target = dir.join("real.json");
        std::fs::rename(&cj, &target).unwrap();
        std::os::unix::fs::symlink(&target, &cj).unwrap();
        assert_eq!(email_of(&dir, 1 << 20), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: autoswitch-pass Belady-thrashes last_word and walled_notifs caches when more than 64 transcripts are active
    #[test]
    fn cached_last_word_and_walled_notifs_hold_over_64_transcripts_without_thrashing() {
        let dir = std::env::temp_dir().join(format!("g5-asw-lru72-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = format!(
            "{}\n",
            json!({"type":"assistant","timestamp":"2026-12-20T05:00:00Z","message":{"role":"assistant","content":"p".repeat(16_000)}})
        );
        let paths: Vec<PathBuf> = (0..72)
            .map(|i| {
                let p = dir.join(format!("s{i:03}.jsonl"));
                std::fs::write(&p, &line).unwrap();
                p
            })
            .collect();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let words = vec!["weekly limit".to_owned()];

        // Pass 1: warm all 72 files in both caches.
        for p in &paths {
            assert!(cached_last_word(p, 1 << 20).unwrap().is_some());
            assert!(cached_walled_notifs(p, 1 << 20, &words).unwrap().is_empty());
        }

        // Pass 2: settled unchanged files must hit cache without LRU thrashing (~2.3 MiB if evicted).
        let mark = fleetd_infra::proc::thread_read_mark();
        for p in &paths {
            assert!(cached_last_word(p, 1 << 20).unwrap().is_some());
            assert!(cached_walled_notifs(p, 1 << 20, &words).unwrap().is_empty());
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(delta < 64 * 1024, "second pass over 72 settled transcripts must not Belady-thrash (< 64 KiB), read {delta} B");
    }

    /// danger: stuck: autoswitch-pass re-decompresses packed `.jsonl.zst` transcripts via `open_own` on every pass instead of caching settled packed summaries
    #[test]
    fn packed_transcript_refusals_and_walled_notifs_cache_without_re_decompressing() {
        let dir = std::env::temp_dir().join(format!(
            "g5-asw-packed-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let packed = dir.join("sess-packed.jsonl.zst");
        let pad = "p".repeat(4_000);
        let mut plain = String::with_capacity(110_000);
        for i in 0..24 {
            plain.push_str(&json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}).to_string());
            plain.push('\n');
        }
        plain.push_str(&json!({"type":"user","timestamp":"2026-12-20T10:00:00Z","message":{"role":"user","content":"<task-notification><task-id>h1</task-id><status>failed</status><summary>You've hit your 5-hour limit</summary></task-notification>"}}).to_string());
        plain.push('\n');
        plain.push_str(&json!({"type":"assistant","isApiErrorMessage":true,"timestamp":"2026-12-20T10:00:05Z","message":{"content":[{"type":"text","text":"You've hit your 5-hour limit"}]}}).to_string());
        plain.push('\n');
        assert!(plain.len() > 96_000 && plain.len() < 128 * 1024, "fixture size {}", plain.len());
        std::fs::write(&packed, fleetd_infra::transcript::stored_frame(plain.as_bytes())).unwrap();

        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let words = vec!["5-hour limit".to_owned()];
        let fused = FusedTailTargets {
            resume_max: 1 << 20,
            helper_words: &words,
            helper_words_key: "k".to_owned(),
            refusal_max: 1 << 20,
        };

        // Pass 1: cold read warms packed caches.
        let (rows1, cursor1, err1) = cached_refusal_rows(&packed, 1 << 20, None, &fused).unwrap();
        assert_eq!((rows1.len(), err1, cursor1["offset"].as_u64()), (1, None, Some(plain.len() as u64)));
        let notifs1 = cached_walled_notifs(&packed, 1 << 20, &words).unwrap();
        assert_eq!(notifs1.len(), 1);
        assert!(notifs1[0].walled && notifs1[0].id == "h1");

        // Pass 2: warm settled reads (cursor at EOF, dry-run None cursor, and 2x walled_notifs) must hit cache (< 16 KiB).
        let mark = fleetd_infra::proc::thread_read_mark();
        let (rows_eof, cursor_eof, err_eof) = cached_refusal_rows(&packed, 1 << 20, Some(&cursor1), &fused).unwrap();
        assert!(rows_eof.is_empty() && err_eof.is_none() && cursor_eof == cursor1);
        let (rows_dry, cursor_dry, err_dry) = cached_refusal_rows(&packed, 1 << 20, None, &fused).unwrap();
        assert_eq!((rows_dry.len(), err_dry, cursor_dry), (1, None, cursor1.clone()));
        assert_eq!(cached_walled_notifs(&packed, 1 << 20, &words).unwrap().len(), 1);
        assert_eq!(cached_walled_notifs(&packed, 1 << 20, &words).unwrap().len(), 1);
        let warm_delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");

        // Corrupting the packed file must invalidate the cache and fail closed.
        std::fs::write(&packed, b"not-zstd").unwrap();
        assert!(cached_refusal_rows(&packed, 1 << 20, Some(&cursor1), &fused).is_err());
        assert!(cached_walled_notifs(&packed, 1 << 20, &words).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            warm_delta < 16 * 1024,
            "warm settled packed transcript reads must hit cache (< 16 KiB), read {warm_delta} B"
        );
    }
}
