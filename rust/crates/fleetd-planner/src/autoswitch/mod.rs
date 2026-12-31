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
mod transcripts;
mod pick;
mod moves;
mod offhome;
mod dialogs;
mod pass;
#[cfg(test)]
mod prod_panic_audit_tests;
#[cfg(test)]
mod hardening_w2_tests;
#[cfg(test)]
mod unreadable_state_warning_tests;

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
use transcripts::{cached_walled_notifs, digest, evict_oldest, transcript_stamp, transcript_tail_cache, CachedEmail, EMAIL_CACHE_MAX_ENTRIES};
#[cfg(test)]
use transcripts::{cached_last_word, cached_refusal_rows, FusedTailTargets};

/// The live pass's worker thread (`serve`): the verb answers within [`ANSWER_S`] (20 s) while the pass runs on.
pub const PASS_THREAD: &str = "autoswitch-pass";
/// The chat room where autoswitch posts notices, pages and pace rows.
pub(crate) const CHAT_ROOM: &str = "alerts";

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

/// The state file the autoswitch pass writes under `.state/`.
pub const STATE_FILE: &str = "autoswitch.json";
/// The log file the autoswitch pass appends to under `.state/`.
pub const LOG_FILE: &str = "autoswitch.log";
/// Seconds after the fleet home moved that a kick/follow looks for Claude Code's account question.
const ACCOUNT_QUESTION_FOLLOW_S: f64 = 300.0;
/// Most seconds between looks for the account question after a move.
const ACCOUNT_QUESTION_FOLLOW_EVERY_S: f64 = 20.0;
/// Seconds between looks at an account near its weekly wall between passes.
const WALL_LOOK_EVERY_S: f64 = 60.0;
/// Seconds `fleet autoswitch` waits for its live pass before answering that the pass is still running (kept under fleetd's 30 s handler bound).
const ANSWER_S: f64 = 20.0;
/// Seconds the StopFailure refusal kick waits to coalesce a burst of refusals into one pass.
const KICK_SETTLE_S: f64 = 15.0;

pub(crate) fn state_path(root: &Path, _s: &Settings) -> PathBuf {
    state_dir(root).join(STATE_FILE)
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
        let rest_dir = fleetd_seats::lifecycle::rest_dir(root);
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

/// The verb on the front's seam: dry runs answer synchronously; live passes run on `PASS_THREAD` within [`ANSWER_S`],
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
    let state_path = state_dir.join(STATE_FILE);
    let log_path = log_path(call.state_root);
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
        Err(mpsc::RecvTimeoutError::Timeout) => CliAnswer::out(0, vec![format!("fleet autoswitch: the pass is still running after {}s (under fleetd's handler bound); it holds the pass lock to its end, so the next pass skips until it is done, and what it decides lands in {}", rule::g(budget.as_secs_f64()), state_path.display())]),
        Err(mpsc::RecvTimeoutError::Disconnected) => CliAnswer::refuse(1, "fleet autoswitch: the pass failed: worker exited without an answer".into()),
    }
}

fn answer_budget(s: &Settings, deadline: Option<std::time::Instant>) -> f64 {
    let budget = ANSWER_S;
    let Some(expires) = deadline else { return budget };
    let whole = s
        .get("fleetd.handler_deadlines_s")
        .get(fleetd_infra::duty::WORDS_OP)
        .and_then(Value::as_f64)
        .unwrap_or(30.0);
    let left = expires.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
    budget.min(left - (whole - budget).max(0.0)).max(0.0)
}

fn panic_words(payload: &(dyn std::any::Any + Send)) -> (String, String) {
    let raw = payload.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "non-string panic".into());
    if let Some((h, _)) = raw.split_once(": ") { if !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return (h.to_owned(), raw); } }
    ("Panic".to_owned(), format!("Panic: {raw}"))
}

fn log_path(root: &Path) -> PathBuf {
    root.join(".state").join(LOG_FILE)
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

/// Coalesced refusal-kick controller: one pending pass at a time, waits [`KICK_SETTLE_S`] (15 s), runs a live
/// autoswitch pass, appends its summary line to `.state/autoswitch.log`, and exits cleanly on `stop()`.
pub struct Kicker {
    state: Mutex<KickState>,
    wake: Condvar,
    pub kick_settle_s: f64,
    pub follow_s: f64,
    pub follow_every_s: f64,
    pub wall_look_every_s: f64,
}

impl Default for Kicker {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            wake: Condvar::new(),
            kick_settle_s: KICK_SETTLE_S,
            follow_s: ACCOUNT_QUESTION_FOLLOW_S,
            follow_every_s: ACCOUNT_QUESTION_FOLLOW_EVERY_S,
            wall_look_every_s: WALL_LOOK_EVERY_S,
        }
    }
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

const REFUSAL_WORD: &str = "weekly limit";

fn refusal_words() -> [String; 1] {
    [REFUSAL_WORD.to_owned()]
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
        if !rule::is_refusal(&refusal_words(), text, Some(error), None) { return false; }
        let wait = self.kick_settle_s;
        if !wait.is_finite() || wait < 0.0 { return false; }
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
            let lp = log_path(&root);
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
        let (every, span) = (self.wall_look_every_s, WALL_LOOK_FOR_S);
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
                    append_log_line(&log_path(root), now, &format!("look: the weekly wall look failed ({kind})"));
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
        if st.stopped || st.follow.as_ref().is_some_and(|h| !h.is_finished()) || !(pass_runs(root) || moved_lately(root, self.follow_s)) { return; }
        let (this, root) = (Arc::clone(self), root.to_path_buf());
        // A thread that does not start leaves the timer's passes, as before.
        st.follow = std::thread::Builder::new().name("autoswitch-follow".into()).spawn(move || {
            while pass_runs(&root) {
                let st = this.state.lock().unwrap_or_else(|e| e.into_inner());
                let (st, _) = this.wake.wait_timeout_while(st, Duration::from_secs(1), |x| !x.stopped).unwrap_or_else(|e| e.into_inner());
                if st.stopped || Instant::now() >= end { return; }
            }
            if !moved_lately(&root, this.follow_s) { return; }
            // A newer kick ends these looks: it makes a pass and looks of its own.
            let mine = this.state.lock().unwrap_or_else(|e| e.into_inner()).kicks;
            fleetd_infra::dutyio::fold("autoswitch-follow", || this.follow_questions(&root, seams.as_ref(), mine, Some(end)));
        }).ok();
    }

    /// THE QUESTION COMES AFTER THE MOVE: Claude Code asks a seat which account its session goes on with at the seat's next message, a minute or two after the pass a limit refusal started moved the fleet home, and the timer's next pass is up to its period (300 s) away.
    fn follow_questions(&self, root: &Path, seams: &dyn Seams, mine: u64, end: Option<Instant>) {
        let Ok(s) = Settings::load(root) else { return };
        let (window, every) = (self.follow_s, self.follow_every_s);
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
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| look_loaded(root, s, seams, now, window))) {
                Ok(true) => {}
                Ok(false) => return,
                Err(payload) => {
                    let (kind, _) = panic_words(payload.as_ref());
                    drop(payload);
                    append_log_line(&log_path(root), now, &format!("look: the account question look a kick follows failed ({kind})"));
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
        let lock = lock_path(root);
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

/// Whether the fleet home moved so lately that its seats are still looked at for the question.
fn moved_lately(root: &Path, window: f64) -> bool {
    let Ok(s) = Settings::load(root) else { return false };
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
    window > 0.0 && alias_moved_ago(root, &s, now).is_some_and(|ago| ago < window)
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
/// `every` ([`ACCOUNT_QUESTION_FOLLOW_EVERY_S`]).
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
    let log = log_path(root);
    let lock = lock_path(root);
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
    let log = log_path(root);
    let _held = if dry {
        None
    } else {
        let dir = state_dir(root);
        let lock = lock_path(root);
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
    lines.extend(pace::flush_givers(&mut pass));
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

/// The one lock a pass and a look hold each other out with.
fn lock_path(root: &Path) -> PathBuf {
    state_dir(root).join("autoswitch.lock.lock")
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
    /// Pending hand-width giver notices collected during pace passes and flushed once per `(family, giver)`.
    giver_notes: Vec<pace::GiverNote>,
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
            giver_notes: Vec::new(),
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
        self.state_dir().join(STATE_FILE)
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
        match self.seams.say(CHAT_ROOM, text, None, None) {
            Ok(()) => "posted".into(),
            Err(e) => format!("post failed ({e})"),
        }
    }

    /// The dedupe latch for the unreadable-state warning: a sibling marker OUTSIDE the state file (the file is the
    /// thing that does not read, so nothing in it can hold the latch), `<state_file>.unreadable-warned` in the state dir.
    fn unreadable_warned_path(&self) -> PathBuf {
        self.state_dir().join(format!("{STATE_FILE}.unreadable-warned"))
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
        !self.dry && fleetd_seats::accountpage::PUSH_ALARM_CLASSES.contains(&class)
    }

    /// Phone text omits full login addresses, paths, and raw diagnostic details.
    fn phone_alarm(&self, body: &str, lines: &mut Vec<String>) -> bool {
        match self.seams.page_owner(fleetd_seats::accountpage::PUSH_TITLE, body) {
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
        match lead {
            Ok(Some(lead)) if !resting(&self.root, &lead, self.now) => match self.seams.say(CHAT_ROOM, body, Some(&lead), Some(key)) {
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
        evict_oldest(&mut guard.email_of, &key, EMAIL_CACHE_MAX_ENTRIES, |e| e.tick);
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

/// How far back (seconds) one pass counts limit refusals from hook-bound transcripts, and grace window after a move.
pub(super) const REFUSAL_WINDOW_S: f64 = 600.0;
/// Maximum distinct off-home config dirs one autoswitch pass gauges, rotating by cursor.
const OFF_HOME_GAUGE_MAX: usize = 4;

impl Pass<'_> {
    // -- the fleet home alias ----------------------------------------------------------------------------------------
    pub fn alias(&self) -> Option<PathBuf> {
        let raw = self.s.text("accounts.fleet_home_path");
        (!raw.is_empty()).then(|| self.expand("accounts.fleet_home_path"))
    }

    pub fn alias_target(&self) -> Option<PathBuf> {
        self.alias().filter(|a| a.symlink_metadata().is_ok()).and_then(|a| real(&a))
    }

    /// History file for fleet-claude-home alias targets.
    fn history_path(&self) -> PathBuf {
        self.root.join("fleet-home-targets.json")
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
        const FLEET_HOME_HISTORY_MAX: usize = 8;
        if let Some(o) = &old {
            let mut prior: Vec<String> = vec![o.display().to_string()];
            if let Ok(doc) = read_json(&self.history_path(), self.bytes("autoswitch.state_max_bytes")) {
                if doc["alias"].as_str() == Some(&alias.display().to_string()) {
                    prior.extend(doc["targets"].as_array().into_iter().flatten().filter_map(Value::as_str)
                        .filter(|t| *t != o.display().to_string() && Path::new(t) != real_t).map(str::to_owned));
                }
            }
            prior.truncate(FLEET_HOME_HISTORY_MAX);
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
    /// inside `orcaread::MAX_AGE_S` is MEASURED. The record is the usage reader's copy of the pane host's, taken up to
    /// 600 s after the host made it, so one past its age is looked for in the host's own before the account reads as
    /// not live.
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
        let fresh = ok_at.is_some_and(|at| self.now - at <= orcaread::MAX_AGE_S) && r.percent.is_some();
        let why = e["why"].as_str().map(str::to_owned).unwrap_or_else(|| ok_at.map_or_else(|| "no fresh reading".to_owned(),
            |at| format!("the usage reader's reading is {:.0} min old, past the {:.0}s max age", (self.now - at) / 60.0, orcaread::MAX_AGE_S)));
        (if fresh { Ok(r) } else { Err(why) }, held)
    }

    /// The pane host's own reading of the account (orcaread.rs) and when it observed it; None when the host has none
    /// inside `orcaread::MAX_AGE_S` or says why not (a sign-in that ended, a rate limit).
    fn host_reading(&self, account: &str) -> Option<(Reading, f64)> {
        let rows = orcaread::account_readings(orcaread::load(&self.root, &self.s).as_ref(), &fleetd_infra::statusline_readings(&self.root), &self.s, self.now);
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
pub const STAMP_KEYS: [&str; 11] = ["capacity.observed_readings", "capacity.pace.recent_window_s",
    "switchrule.blind_destination", "switchrule.excluded_homes",
    "switchrule.fallback_order", "switchrule.last_resort_homes",
    "switchrule.proof_models", "switchrule.reading_stale_pct",
    "switchrule.require_live_reading",
    "switchrule.week_room_pct", "switchrule.week_wall_pct"];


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
