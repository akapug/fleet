//! Duty 1: daemon front, protocol, router.

#![deny(unsafe_code)]

pub use fleetd_infra::accept;

// A unit test that a sibling thread's fork would race runs alone in a child copy of this binary (rust/testsupport/alone.rs);
// declared first so its `alone!()` macro is in scope for every module below.
#[cfg(test)]
#[macro_use]
#[path = "../../../testsupport/alone.rs"]
mod alone;
// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
pub mod auth;
mod break_glass;
pub mod brief;
mod chatkeep;
mod chatseam;
mod landdoor;
mod landrecord;
pub mod landtasks;
pub mod landtell;
mod lead_handoff;
mod readiness;
pub mod togglecli;
mod sessionseam;
pub mod caller;
pub mod capabilities;
pub mod capsule;
pub mod claudewrites;
pub mod cmd;
pub mod contextloop;
pub mod calls;
pub mod duty;
pub mod fab_alarm;
pub mod fab_share;
pub mod fab_eval;
mod frictionpass;
mod passworker;
pub mod handover;
pub mod harness;
pub mod heap;
pub mod invocation;
pub mod keys;
pub mod listen;
pub mod meter;
pub mod modules_tools;
pub mod notary;
mod now;
pub mod pager;
pub mod phase;
pub mod precompute;
pub mod proc;
pub mod project_setup;
mod projects;
mod piusage;
pub mod proxyusage;
pub mod recorder;
pub(crate) mod refusal_notice;
pub mod rename_seams;
pub mod residentpasses;
mod roomlines;
mod sharedpush;
pub mod routes;
mod secondtry;
pub mod server;
mod sharedff;
pub mod settings;
pub mod startlog;
mod testtime;
pub mod tick;
pub mod undo;
mod unit_identity;
pub mod utilization;
pub mod watchdog;
mod verbs;
pub mod wire;
pub mod words;

use fleetd_actuators::notify_cli::{self, Host, PhoneOutcome};
use fleetd_infra::duty::{CliAnswer, Duty};
use fleetd_infra::time::now_epoch as epoch_now;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "daemon front, protocol, router";

/// Every duty linked into the server, by PLAN.md's number: the names a typed refusal and the ledger say.
pub const DUTIES: [(u8, &str); 14] = [
    (1, DUTY),
    (2, fleetd_seats::DUTY),
    (3, fleetd_fab::DUTY),
    (4, fleetd_gates::DUTY),
    (5, fleetd_bones::DUTY),
    (6, fleetd_hooks::DUTY),
    (7, fleetd_release::DUTY),
    (8, fleetd_tasks::DUTY),
    (9, fleetd_chat::DUTY),
    (10, fleetd_planner::DUTY),
    (11, fleetd_store::DUTY),
    (12, fleetd_console::DUTY),
    (13, fleetd_housekeeping::DUTY),
    (14, fleetd_actuators::DUTY),
];

/// The name PLAN.md gives duty `n`, or None for a number it does not have.
pub fn duty_name(n: u8) -> Option<&'static str> {
    DUTIES.iter().find(|(d, _)| *d == n).map(|(_, name)| *name)
}

pub fn duties(global: &Path) -> Result<Vec<Arc<dyn Duty>>, String> {
    duties_at(global, global, &global.join(settings::Settings::defaults().chat_dir))
}

pub(crate) const AUTOSWITCH_PASS_CENSUS_MAX: usize = 16;

pub struct AutoswitchSeams {
    pub seats: Arc<fleetd_seats::SeatsDuty>,
    chat: Option<(landtell::Say, residentpasses::Setting)>,
    owner_push: Option<NotifyPush>,
    orca_agy: bool,
    asks: Option<Arc<fleetd_chat::ChatDuty>>,
    /// Per-thread pass-scoped fresh census shared across `census_with_gap`, `working`, `stopped`, and `agy_live`
    /// inside a single autoswitch pass (bounded to 16 concurrent threads, cleared on every mutation and at pass end).
    pass_census: std::sync::Mutex<std::collections::HashMap<std::thread::ThreadId, Option<Arc<fleetd_seats::census::Census>>>>,
}

impl AutoswitchSeams {
    /// Duty 2's doors alone: the lead, chat rows, and owner page stay unbound.
    pub fn new(seats: Arc<fleetd_seats::SeatsDuty>) -> Self {
        AutoswitchSeams {
            seats,
            chat: None,
            owner_push: None,
            orca_agy: false,
            asks: None,
            pass_census: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn pass_or_fresh_census(&self) -> Arc<fleetd_seats::census::Census> {
        let tid = std::thread::current().id();
        let in_pass = {
            let guard = self.pass_census.lock().unwrap_or_else(|e| e.into_inner());
            match guard.get(&tid) {
                Some(Some(cached)) => return Arc::clone(cached),
                Some(None) => true,
                None => false,
            }
        };
        let fresh = Arc::new(self.seats.walk_census());
        if in_pass {
            let mut guard = self.pass_census.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.get_mut(&tid) {
                *slot = Some(Arc::clone(&fresh));
            }
        }
        fresh
    }

    fn drop_pass_census(&self) {
        let tid = std::thread::current().id();
        let mut guard = self.pass_census.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get_mut(&tid) {
            *slot = None;
        }
    }

    /// Enable automatic Orca Antigravity account discovery/switching via `orca account list`/`select` (live front).
    pub fn with_orca_agy(mut self) -> Self {
        self.orca_agy = true;
        self
    }

    /// The lead in duty 2's paging order read through the fleet settings fold, and the pass's rows written into the chat
    /// store at `chat_dir` (its keys under `state_root`) from the `autoswitch` machine sender.
    pub fn with_chat(mut self, chat_dir: &Path, state_root: &Path, setting: residentpasses::Setting) -> Self {
        self.chat = Some((landtell::autoswitch(chat_dir, state_root), setting));
        self
    }

    /// Duty 9's record of the asks that wait for a seat's answer (the pace pass).
    fn with_asks(mut self, chat: Arc<fleetd_chat::ChatDuty>) -> Self {
        self.asks = Some(chat);
        self
    }

    fn with_owner_push(mut self, push: NotifyPush) -> Self {
        self.owner_push = Some(push);
        self
    }
}

fn is_plain_orca_account_list(argv: &[String]) -> bool {
    argv.len() >= 3
        && argv[1] == "account"
        && argv[2] == "list"
        && !argv[3..].iter().any(|a| a == "--agent")
}

/// Route `orca account list --json` over duty 2's Orca runtime unix socket (0 subprocess spawns, avoiding the ~86 MB
/// Electron `orca-ide` AppImage boot on every `agy-usage` and `autoswitch` pass), falling back to `agymeter::exec_bounded`
/// for non-list verbs (`account select`, `--agent` fallback) or when no runtime socket answers here.
pub fn orca_exec_via_seats(
    seats: &fleetd_seats::SeatsDuty,
    argv: &[String],
    cwd: &Path,
    timeout_s: f64,
) -> Result<String, String> {
    if is_plain_orca_account_list(argv) {
        if let Some(Ok(reply)) = seats.orca_runtime_account_list(Some(timeout_s), true) {
            return Ok(serde_json::json!({"ok": true, "result": reply}).to_string());
        }
    }
    // Never the bare word: `orca` on a desktop's PATH is GNOME's screen reader, and it starts on words it does not know.
    let mut argv = argv.to_vec();
    if let Some(exe) = argv.first_mut() {
        *exe = fleetd_seats::host::orca::program(exe).map_err(|e| e.to_string())?;
    }
    fleetd_planner::agymeter::exec_bounded(&argv, &[], cwd, timeout_s)
}

pub const AUTOSWITCH_BY: &str = fleetd_seats::helperdoor::WALL_SWITCH;

fn record_map(record: &serde_json::Value) -> Result<&serde_json::Map<String, serde_json::Value>, String> {
    record.as_object().ok_or_else(|| "the record is not an object".to_owned())
}

impl fleetd_planner::autoswitch::Seams for AutoswitchSeams {
    fn host_accounts(&self) -> Result<Vec<fleetd_planner::autoswitch::HostAccount>, String> {
        let rows = self.seats.host_claude_accounts().map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(|a| fleetd_planner::autoswitch::HostAccount {
            id: a.id,
            email: a.email.unwrap_or_default(),
            home: a.home.unwrap_or_default(),
            reading: a.reading,
            active: a.active,
        }).collect())
    }

    fn host_exposure(&self) -> Result<Option<String>, String> {
        self.seats.host_switch_exposure().map_err(|e| e.to_string())
    }

    fn host_select(&self, id: &str) -> Result<(), String> {
        self.drop_pass_census();
        self.seats.host_select_claude(id, None, None).map(|_| ()).map_err(|e| e.to_string())
    }

    /// One census walk; an unread proc listing is UNKNOWN, while a partial per-pid walk still returns the observed rows
    /// for positive evidence (refusal reads, live dialogs). Absence proofs use [`Self::census_with_gap`].
    fn census(&self) -> Result<Vec<fleetd_planner::autoswitch::Proc>, String> {
        self.census_with_gap().map(|(rows, _)| rows)
    }

    fn begin_pass(&self) {
        let tid = std::thread::current().id();
        let mut guard = self.pass_census.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= AUTOSWITCH_PASS_CENSUS_MAX && !guard.contains_key(&tid) {
            guard.clear();
        }
        guard.insert(tid, None);
    }

    fn invalidate_pass(&self) {
        self.drop_pass_census();
    }

    fn end_pass(&self) {
        let tid = std::thread::current().id();
        self.pass_census.lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
    }

    fn census_with_gap(&self) -> Result<(Vec<fleetd_planner::autoswitch::Proc>, Option<String>), String> {
        let census = self.pass_or_fresh_census();
        if let fleetd_seats::census::Seats::Unknown(why) = census.seats() {
            return Err(format!("unread: {why}"));
        }
        let gap = (!census.complete()).then(|| {
            let mut gaps: Vec<String> = census.unreadable().into_iter().map(|(source, why)| format!("{source:?}: {why}")).collect();
            if !census.skipped.is_empty() {
                gaps.push(format!("{} skipped", census.skipped.len()));
            }
            if !census.unclassified.is_empty() {
                gaps.push(format!("{} unclassified", census.unclassified.len()));
            }
            format!("incomplete: {}", if gaps.is_empty() { "census incomplete".to_owned() } else { gaps.join("; ") })
        });
        let rows = census
            .rows
            .iter()
            .map(|r| fleetd_planner::autoswitch::Proc {
                seat: r.seat.clone().filter(|s| !s.is_empty()),
                session: r.session.clone().filter(|s| !s.is_empty()),
                home: r.home.clone().filter(|h| !h.is_empty()),
                claude: r.cli == "claude",
                child: r.child,
                headless: r.headless,
            })
            .collect();
        Ok((rows, gap))
    }

    fn records(&self) -> Result<Vec<(String, serde_json::Value)>, String> {
        Ok(self.seats.records()?.into_iter().map(|(seat, rec)| (seat, serde_json::Value::Object(rec))).collect())
    }

    fn exec(&self, argv: &[String], env: &[(String, String)], cwd: &Path, timeout_s: f64) -> Result<String, String> {
        fleetd_planner::agymeter::exec_bounded(argv, env, cwd, timeout_s)
    }

    fn prepare_home(&self, home: &str) -> Result<String, String> {
        self.seats.render_harness_keys(home)
    }

    fn orca_exec(&self, argv: &[String], timeout_s: f64) -> Result<String, String> {
        if !self.orca_agy {
            return Err(fleetd_planner::autoswitch::NOT_BOUND.into());
        }
        let cwd = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        orca_exec_via_seats(&self.seats, argv, &cwd, timeout_s)
    }

    fn pane_wall(&self, seat: &str) -> Result<Option<String>, String> {
        self.seats.pane_wall(seat, epoch_now())
    }

    /// Duty 2's own word for a working seat — the read `fleet seat state` shows: its turn mid, or a live tool process
    /// of its own past its turn end (its helpers, a fab job; fleetd_seats::working). The agy pass asks it before it
    /// treats a wall park or banner as in force, so a seat waiting on its helpers is never read as quiet.
    fn working(&self, seat: &str) -> Result<Option<String>, String> {
        let census = self.pass_or_fresh_census();
        let (verdict, facts) = self.seats.verdict_lazy_in(seat, &census)?;
        Ok((verdict.state == fleetd_seats::state::WORKING)
            .then(|| facts.details.get("turn").cloned().unwrap_or_else(|| "its turn is mid".to_owned())))
    }

    fn stopped(&self, seat: &str) -> Result<Option<String>, String> {
        let census = self.pass_or_fresh_census();
        let (verdict, facts) = self.seats.verdict_lazy_in(seat, &census)?;
        let gone = matches!(&facts.program, fleetd_seats::Fact::Word(word) if word == fleetd_seats::state::NOT_RUNNING);
        Ok(gone.then(|| verdict.state.to_owned()))
    }

    fn agy_live(&self, seat: &str, record: &serde_json::Value) -> Result<Option<(String, String)>, String> {
        let census = self.pass_or_fresh_census();
        self.seats.agy_live_with(seat, record_map(record)?, &census)
    }

    fn put_record(&self, seat: &str, was: &serde_json::Value, now: &serde_json::Value) -> Result<(), String> {
        self.drop_pass_census();
        self.seats.put_record_if(seat, record_map(was)?, record_map(now)?)
    }

    fn relaunch(&self, seat: &str, ask: &fleetd_planner::autoswitch::Relaunch) -> Result<fleetd_planner::autoswitch::Started, String> {
        self.drop_pass_census();
        let record = self.seats.records()?.remove(seat).ok_or("no seat record")?;
        let recorded = record.get("session").and_then(serde_json::Value::as_str).unwrap_or_default();
        let session = ask.session.as_deref().filter(|s| !s.is_empty());
        if let Some(live) = session.filter(|s| *s != recorded) {
            return Err(format!("its conversation {live} is not its record's ({recorded}); a relaunch onto it would start beside the live process, so nothing was asked"));
        }
        let mut args = if ask.no_drain {
            vec![seat.to_owned(), "--no-drain".into(), "--why".into(), ask.why.clone()]
        } else {
            let cwd = ["worktree", "repo"].iter().find_map(|k| record.get(*k).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
            if let Some(cwd) = cwd.map(Path::new) {
                self.seats.seed_for_start(seat, cwd, fleetd_seats::home::CLAUDE_LOCK_WAIT)
                    .and_then(|_| self.seats.verify_start_trust(seat, cwd))
                    .map_err(|e| format!("its folder trust on its new home did not hold ({e}); nothing was typed, stopped or started"))?;
            }
            if ask.turn_end {
                // At the seat's turn end (no --now, no --no-drain): its exit is typed now, Claude Code holds it to the turn
                // end, and the seat waker starts it again on the record's home (duty 2's queued relaunch). rc 0 is queued.
                vec![seat.to_owned(), "--why".into(), ask.why.clone()]
            } else {
                vec![seat.to_owned(), "--now".into(), ask.why.clone()]
            }
        };
        args.extend(session.into_iter().flat_map(|s| ["--session".to_owned(), s.to_owned()]));
        args.extend(ask.first_turn.iter().flat_map(|t| ["--first-turn".to_owned(), t.clone()]));
        let (answer, still_runs) = if ask.no_drain && ask.turn_end { self.seats.relaunch_between_turns_as_kernel(AUTOSWITCH_BY, &args) } else { self.seats.relaunch_as_kernel(AUTOSWITCH_BY, &args) };
        let said: Vec<&String> = answer.lines.iter().chain(&answer.notes).filter(|l| !l.trim().is_empty()).collect();
        let detail: String = said.last().map_or("no output", |l| l.as_str()).chars().take(300).collect();
        // A refusal after the stop names what the census read of the old process: ended only when it read gone.
        match (answer.rc, still_runs) {
            // Refused at the stop itself, whatever the census reads since.
            (1.., _) if detail.contains(fleetd_planner::autoswitch::TURN_STARTED) => Err(detail),
            (0, _) => Ok(fleetd_planner::autoswitch::Started { ok: true, queued: true, detail, old_gone: Some(true) }),
            (_, Some(true)) => Err(detail),
            (_, Some(false)) => Ok(fleetd_planner::autoswitch::Started { ok: false, queued: true, detail: format!("{detail}; its old process ended"), old_gone: Some(true) }),
            (_, None) => Ok(fleetd_planner::autoswitch::Started { ok: false, queued: true, old_gone: None,
                detail: format!("{detail}; whether its old process ended is UNKNOWN (the census did not read)") }),
        }
    }

    fn park(&self, seat: &str, until: f64, why: &str, answers: bool) -> Result<String, String> {
        self.drop_pass_census();
        self.seats.rest_until(seat, until, why, AUTOSWITCH_BY, answers, epoch_now()).map(|phrase| format!("rested ({phrase})"))
    }

    fn lead(&self, seat: &str) -> Result<Option<String>, String> {
        let (_, setting) = self.chat.as_ref().ok_or(fleetd_planner::autoswitch::NOT_BOUND)?;
        let record = self.seats.records()?.remove(seat).unwrap_or_default();
        Ok(self.seats.lead_for(&record, &|key| setting.found(key)))
    }

    /// One keyed machine row from `autoswitch`: a DM to `dm` when one is named, else into `room`. A DM with no key of its
    /// own is keyed by its text (as main's DM door keyed it), so a page a later pass repeats word for word writes nothing new.
    fn say(&self, room: &str, text: &str, dm: Option<&str>, key: Option<&str>) -> Result<(), String> {
        let (say, _) = self.chat.as_ref().ok_or(fleetd_planner::autoswitch::NOT_BOUND)?;
        let derived = (dm.is_some() && key.is_none()).then(|| format!("autoswitch/{}", &fleetd_infra::crypto::sha256_hex(text.as_bytes())[..16]));
        say(room, text, dm, key.or(derived.as_deref()))
    }

    fn page_owner(&self, title: &str, body: &str) -> Result<String, String> {
        let push = self.owner_push.as_ref().ok_or(fleetd_planner::autoswitch::NOT_BOUND)?;
        phone_owner(push, title, body)
    }

    fn open_asks(&self, seat: &str) -> Result<Vec<fleetd_planner::autoswitch::OpenAsk>, String> {
        let chat = self.asks.as_ref().ok_or(fleetd_planner::autoswitch::NOT_BOUND)?;
        Ok(chat.open_asks(seat)?.into_iter().map(|a| fleetd_planner::autoswitch::OpenAsk { id: a.id, room: a.room, from: a.from, seen: a.seen }).collect())
    }

    fn put_ask(&self, seat: &str, rest_at: f64, line: &str) -> Result<String, String> {
        self.drop_pass_census();
        use fleetd_seats::duty::TypeAs;
        match fleetd_seats::duty::seat_type_past_rest(&self.seats, seat, AUTOSWITCH_BY, line, rest_at) {
            TypeAs::Sent(said) => Ok(said),
            TypeAs::Held(why) | TypeAs::Refused(why) => Err(why),
            TypeAs::Usage => Err("the line was empty".into()),
        }
    }

    fn unrest(&self, seat: &str, why: &str) -> Result<String, String> {
        self.drop_pass_census();
        match self.seats.rest_end(seat, AUTOSWITCH_BY, "derived", Some(why), epoch_now())? {
            Some(_) => Ok("its rest ended".into()),
            None => Ok("no rest stood".into()),
        }
    }

    /// The agy switch moves one seat off its walled account and starts it: the wall door lets it go first.
    fn lift(&self, seat: &str, episode: &str, why: &str) -> Result<String, String> {
        self.drop_pass_census();
        self.seats.wall_lift(seat, episode, why)
    }

    fn pane(&self, seat: &str) -> Result<Option<fleetd_planner::autoswitch::DialogPane>, String> {
        let sight = self.seats.pane_sight(seat, self.seats.pane_tail_lines())?;
        Ok(sight.map(|s| fleetd_planner::autoswitch::DialogPane {
            screen: s.screen,
            binding: s.binding.map(|b| fleetd_planner::autoswitch::DialogBinding { pane: b.pane, generation: b.generation, session: b.session }),
            why: s.why,
        }))
    }

    /// Read-only tail of `seat`'s pane screen (0 /proc census walks) for quiet-seat post-switch looks.
    fn pane_screen(&self, seat: &str) -> Option<Result<Option<String>, String>> {
        Some(self.seats.pane_screen(seat, self.seats.pane_tail_lines()))
    }

    /// ONE Enter through duty 2's fenced write ([`fleetd_seats::SeatsDuty::type_if`]), claimed once per conversation
    /// generation and limit refusal ([`dialog_attempt`]).
    fn enter(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, refusal: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        self.drop_pass_census();
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &dialog_attempt(refusal), fleetd_seats::duty::FenceWrite::Enter, self.seats.pane_tail_lines(), expect))
    }

    /// ONE resume line through the same fence, into a composer the host's conditional send proves empty.
    fn type_line(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, refusal: &str, line: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        self.drop_pass_census();
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &dialog_attempt(refusal), fleetd_seats::duty::FenceWrite::Line(line), self.seats.pane_tail_lines(), expect))
    }

    /// One key of the account question's answer through the same fence (`FenceWrite::Answer`), claimed once per step and
    /// conversation generation ([`ACCOUNT_ATTEMPT`]). `autoswitch.account_copy_auto_send` decides whether one is ever asked.
    fn account_key(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, key: fleetd_planner::autoswitch::DialogKey, step: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        self.drop_pass_census();
        use fleetd_planner::autoswitch::DialogKey;
        use fleetd_seats::duty::{AnswerKey, FenceWrite};
        let key = match key { DialogKey::Up => AnswerKey::Up, DialogKey::Down => AnswerKey::Down, DialogKey::Enter => AnswerKey::Enter };
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &format!("{ACCOUNT_ATTEMPT}/{step}"), FenceWrite::Answer(key), self.seats.pane_tail_lines(), expect))
    }

    /// The copied session's `/rename`, through duty 2's fence ([`fleetd_seats::SeatsDuty::rename_session`]).
    fn rename(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, expect: &dyn Fn(&str) -> bool) -> Result<Option<fleetd_planner::autoswitch::DialogSent>, String> {
        self.drop_pass_census();
        self.seats.rename_session(seat, &fence_binding(binding), self.seats.pane_tail_lines(), expect)?.map(dialog_sent).transpose()
    }

    /// The one hold gate every pane typer shares.
    fn held(&self, seat: &str) -> Result<Option<String>, String> {
        Ok(self.seats.seat_held(seat))
    }
}

pub const DIALOG_ATTEMPT: &str = "limit-dialog";

pub fn dialog_attempt(refusal: &str) -> String {
    if refusal.is_empty() { DIALOG_ATTEMPT.to_owned() } else { format!("{DIALOG_ATTEMPT}/{refusal}") }
}

/// The fence attempt the account question's keys are claimed under, with the step's own name (page, key, row) after it: an
/// answer is several presses, and each goes at most once per conversation generation.
pub const ACCOUNT_ATTEMPT: &str = "account-question";

fn fence_binding(b: &fleetd_planner::autoswitch::DialogBinding) -> fleetd_seats::duty::PaneBinding {
    fleetd_seats::duty::PaneBinding { pane: b.pane.clone(), session: b.session.clone(), generation: b.generation.clone() }
}

/// A fenced write's answer in the planner's words: a refusal is `Err` (nothing typed), an unconfirmed send is `Ok` with
/// `confirmed` false (it may have gone: spent), and both carry the measured window.
fn dialog_sent(fenced: fleetd_seats::duty::Fenced) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
    use fleetd_seats::duty::Fenced;
    match fenced {
        Fenced::Sent(w) => Ok(fleetd_planner::autoswitch::DialogSent { confirmed: true, window: w.say(), why: None }),
        Fenced::Unknown(why, w) => Ok(fleetd_planner::autoswitch::DialogSent { confirmed: false, window: w.say(), why: Some(why) }),
        Fenced::Refused(why) => Err(why),
    }
}

type NotifyPush = Arc<dyn Fn(&str, &str, &str, &str) -> (CliAnswer, PhoneOutcome) + Send + Sync>;

/// The owner's phone page of the autoswitch pass and of the pane sensor's account question. The CLI exits zero on policy
/// holds too; only transport acceptance acknowledges a page.
fn phone_owner(push: &NotifyPush, title: &str, body: &str) -> Result<String, String> {
    match push(body, "storm", "autoswitch", title).1 {
        PhoneOutcome::Sent => Ok("paged".into()),
        PhoneOutcome::Held => Err("held by the phone policy".into()),
        PhoneOutcome::NotSent => Err("duty 14 did not acknowledge phone delivery".into()),
    }
}

/// The resident planner's duty 14 door: same caller grants, transport and policy for both consumers.
fn notify_push(global: &Path, state_root: &Path) -> NotifyPush {
    let (push_global, push_state) = (global.to_path_buf(), state_root.to_path_buf());
    Arc::new(move |body, kind, source, title| {
        let caller = serde_json::json!({
            "name": source,
            "capabilities": ["events.append", "tool_secrets.use"],
        });
        let ctx = fleetd_actuators::Duty14Context::new(&push_state, &push_state)
            .with_global(&push_global)
            .with_caller(Some(caller))
            .with_stdin(body);
        notify_cli::push_with_outcome(&["push", "--title", title, "--kind", kind], &ctx, &Host::resident())
    })
}

struct FrontOwnerNotifier {
    global: PathBuf,
}

impl fleetd_tasks::owner::OwnerNotifier for FrontOwnerNotifier {
    fn unreachable_note(&self) -> Option<String> {
        fleetd_actuators::notify_cli::owner_unreachable_note(&self.global)
    }

    fn push_card(&self, body: &str, title: &str, card_id: &str) -> bool {
        fleetd_actuators::notify_cli::owner_push_card(&self.global, body, title, card_id)
    }
}

/// The console's Web Push hub as duty 14's second leg.
struct HubLeg {
    hub: Arc<fleetd_console::PushHub>,
    state_root: PathBuf,
    global: PathBuf,
}

impl HubLeg {
    /// The page a press opens: the one the sender named, that of the thing its machine source watches, or the agent who sent it.
    /// On You is for what waits for him, and for what no page here is about.
    fn page(&self, source: &str, reference: Option<&str>) -> String {
        let agent = |name: &str| fleetd_seats::carryoptin::record_of(Some(&self.state_root), &self.global, name).map(|_| format!("/seats/{name}"));
        let named = reference.filter(|r| r.starts_with('/')).map(str::to_owned);
        named.or_else(|| Some(match source {
            "seat-events" | "hand-stop" => return agent(reference?.split('@').next()?),
            "incidents" => "/health",
            "autoswitch" | "proxywatch" => "/capacity",
            "land-still" | "keeper-lag" => "/landed",
            "tmp-quota" => "/drives",
            "hw-vitals" | "node-down-watch" | "box-booking" => "/nodes",
            sender => return agent(sender),
        }.to_owned())).unwrap_or_else(|| "/on-you".to_owned())
    }
}

impl fleetd_actuators::notify_cli::WebLeg for HubLeg {
    fn ready(&self) -> bool {
        self.hub.ready()
    }

    /// The retry pass names a batch as `id,id`: the phone gets one message, on the card that waited longest.
    fn send(&self, m: &fleetd_actuators::notify_cli::WebMessage) -> Result<(), String> {
        match m.card {
            Some(ids) => self.hub.send_card(ids.split(',').next().unwrap_or(""), m.id, m.kind),
            None => self.hub.send_alarm(m.title, m.body, &self.page(m.source, m.reference), m.id, m.kind),
        }
    }
}

/// Binds Web Push beside ntfy for every push this process makes over `global`.
pub(crate) fn bind_web_leg(state_root: &Path, global: &Path) {
    if let Some(hub) = owner_push_hub(state_root, global) {
        fleetd_actuators::notify_cli::bind_web_leg(global, Arc::new(HubLeg { hub, state_root: state_root.to_path_buf(), global: global.to_path_buf() }));
    }
}

/// The Web Push hub, or None with the reason on stderr: a push file that does not open costs the push, never the front.
pub(crate) fn owner_push_hub(state_root: &Path, global: &Path) -> Option<Arc<fleetd_console::PushHub>> {
    fleetd_console::PushHub::open(state_root, global)
        .map_err(|e| eprintln!("fleetd: Web Push is off, its files under run/owner-push* did not open: {e}"))
        .ok()
}

pub fn duties_at(global: &Path, state_root: &Path, chat_dir: &Path) -> Result<Vec<Arc<dyn Duty>>, String> {
    duties_at_home(global, state_root, chat_dir, None)
}

fn resolve_duty(global: &Path, state_root: &Path, estate_home: Option<&Path>) -> Result<fleetd_store::ResolveDuty, String> {
    let duty = fleetd_store::ResolveDuty::new(global).with_operator_bindings(state_root)?;
    let Some(home) = estate_home else {
        let state_root = state_root.to_owned();
        return Ok(duty.with_derived_estate(Box::new(move |registry| {
            Some((identity_scope(&state_root).ok().flatten()?, derived_estate_home(registry)?))
        })));
    };
    let (registry_path, authored_path) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let registry = fleetd_store::registry_read::Registry::new(&registry_path, &authored_path)?;
    duty.with_estate_binding(state_root, &registry, identity_scope(state_root)?, home)
}

/// The estate home the registry fold itself names, when it names exactly one: the single LOCAL project record whose `path` is an absolute directory that exists on this machine.
fn derived_estate_home(registry: &fleetd_store::registry_read::Registry) -> Option<PathBuf> {
    let fleetd_infra::pyjson::PyJson::Object(records) = &registry.fold().ok()?.projects else {
        return None;
    };
    let mut homes = records.iter().filter_map(|(_, record)| {
        let external = fleetd_infra::pyjson::truthy_opt(record.get("external"))
            || ["kind", "status"]
                .iter()
                .any(|&f| record.get(f).and_then(fleetd_infra::pyjson::PyJson::as_str) == Some("external"));
        if external {
            return None;
        }
        let path = Path::new(record.get("path")?.as_str()?);
        (path.is_absolute() && path.is_dir()).then(|| path.to_path_buf())
    });
    match (homes.next(), homes.next()) {
        (Some(home), None) => Some(home),
        _ => None,
    }
}

/// The Store's own `(project_id, repo_id)` pair: the one project that is not a per-project issued scope
/// (`fleetd-scope-v1:` — the workspace's per-project identity scopes), or None when the store names none or several.
/// A store that will not read is no scope (refused by `estate`'s own sentence).
fn identity_scope(state_root: &Path) -> Result<Option<(String, String)>, String> {
    const ISSUED_SCOPE_PREFIX: &str = "fleetd-scope-v1:";
    // Read-only: compose runs before server::take_identity_store claims writer.lock, and in a handover the front being
    // replaced still holds it, so a writer open here fails WRITER_LOCKED and the successor rolls back.
    let rows = fleetd_seats::identity::store::shared::project_repos_ro(state_root)
        .map_err(|e| format!("identity scope: {}", e.text()))?
        .unwrap_or_default();
    // Every non-issued project is kept, repository or not: a project with no repository must make the set ambiguous
    // (`None`), never be skipped so another project reads as the sole estate pair.
    let mut estate: Vec<(String, Option<String>)> = Vec::new();
    for (project, repo) in rows {
        if project.starts_with(ISSUED_SCOPE_PREFIX) {
            continue;
        }
        estate.push((project, repo));
    }
    match estate.as_slice() {
        [(project, Some(repo))] => Ok(Some((project.clone(), repo.clone()))),
        _ => Ok(None),
    }
}

pub fn duties_at_home(
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    estate_home: Option<&Path>,
) -> Result<Vec<Arc<dyn Duty>>, String> {
    if estate_home.is_none() {
        return duties_at_kernel_if(global, state_root, chat_dir, false);
    }
    compose(global, state_root, chat_dir, false, false, estate_home)
}

pub fn duties_at_kernel_if(global: &Path, state_root: &Path, chat_dir: &Path, kernel: bool) -> Result<Vec<Arc<dyn Duty>>, String> {
    duties_at_kernel_with_fab(global, state_root, chat_dir, kernel, None)
}

/// Like [`duties_at_kernel_if`], with an explicit fab home in place of `FAB_HOME` (so tests do not mutate process env).
pub fn duties_at_kernel_with_fab(
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    kernel: bool,
    fab_home: Option<&Path>,
) -> Result<Vec<Arc<dyn Duty>>, String> {
    compose_with_hub_and_opening(global, state_root, chat_dir, false, kernel, None, None, None, fab_home).map(|(duties, _)| duties)
}

/// `duties_at`, with duty 5's clock started held (`Bones::start_held`) when `held`: the served front's composition (`run`), whose mounts never wait on a pass's first run and whose clock runs once the front serves (`Duty::serving`).
fn compose(global: &Path, state_root: &Path, chat_dir: &Path, held: bool, kernel: bool, estate_home: Option<&Path>) -> Result<Vec<Arc<dyn Duty>>, String> {
    compose_with_hub_and_opening(global, state_root, chat_dir, held, kernel, estate_home, None, None, None).map(|(duties, _)| duties)
}

/// The one shared-room home for this chat folder: reads `chat.shared_rooms` live, never blocks start.
fn shared_home(chat_dir: &Path, state_root: &Path, global: &Path) -> Option<Arc<dyn fleetd_chat::fleets::SharedHome>> {
    let store = fleetd_chat::ChatStore::new(chat_dir, state_root).with_settings_root(global);
    Some(fleetd_chat::SharedRooms::for_store(&store))
}

#[allow(clippy::too_many_arguments)]
fn compose_with_hub_and_opening(
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    held: bool,
    kernel: bool,
    estate_home: Option<&Path>,
    opening_slot: Option<Arc<std::sync::OnceLock<fleetd_bones::stack_pass::StoreOpening>>>,
    web_slots: Option<server::WebStackSlots>,
    fab_home_override: Option<&Path>,
) -> Result<(Vec<Arc<dyn Duty>>, fleetd_bones::stack_pass::look::Held), String> {
    // The ledger line bound before any duty reads a ledger: duty construction below (settings folds, task and chat
    // ledgers) reads lines, and server::start, which also sets it, runs only after compose. A settings file that does
    // not read leaves the shipped bound; server::start refuses it with its reason.
    if let Ok((settings, _)) = crate::settings::Settings::read(global) {
        fleetd_infra::lines::set_line_max(settings.ledger_line_max_bytes);
    }
    let (workgc_land_reader, lands_reader, seat_lands_reader, shared_lands) = landrecord::land_readers(global);
    fleetd_tasks::workgc::bind_land_reader(workgc_land_reader);
    // Before any duty can raise an alarm: the console's Web Push hub over `state_root/run/`, the files the console's
    // own hub reads. `console.push_enabled` (default off) gates what it sends.
    bind_web_leg(state_root, global);
    let bones = match (kernel, held) {
        (false, _) => fleetd_bones::Bones::compose(global),
        (true, true) => fleetd_bones::Bones::start_held(global).inspect(|b| {
            b.bind_retro_tell(landtell::bones(chat_dir, state_root));
        }),
        (true, false) => fleetd_bones::Bones::start_with_retro_tell(global, false, landtell::bones(chat_dir, state_root)),
    };
    let bones = Arc::new(bones.map_err(|e| format!("duty 5: {e}"))?);
    bones.bind_away(away(global, chat_dir));
    bones.bind_keeper(keeper(global));
    startlog::stage("duty 5 clock");
    // Duty 13's doctor reads duty 5's source census ("resident sources") and answers duty 11's `fleet store doctor` word.
    let kernel = Arc::clone(&bones);
    let pager_global = global.to_path_buf();
    let housekeeping = Arc::new(
        fleetd_housekeeping::HousekeepingDuty::new(global, state_root, chat_dir)
            .with_sources(Arc::new(move || kernel.cli(&["q".to_string(), "sources".to_string()]).lines))
            .with_owner_pager(Arc::new(move |text: &str| {
                fleetd_actuators::notify_cli::owner_push(&pager_global, text, "tmp quota", "storm", "tmp-quota", None)
            }))
            .with_gc_doors(Arc::new(fleetd_actuators::superfan::ask_route), Arc::new(fleetd_actuators::notify_cli::owner_push),
                Arc::new(fleetd_hooks::powercompact::answered_in))
            .with_shared_checkout({
                let global = global.to_path_buf();
                Arc::new(move || sharedff::checkout(&global, phase::own_release_root().as_deref()))
            }),
    );
    let doctor = Arc::clone(&housekeeping);
    let store = Arc::new(resolve_duty(global, state_root, estate_home)
        .map_err(|e| format!("duty 11: {e}"))?
        .with_doctor(Arc::new(move |rest: &[&str]| doctor.store_doctor(rest))));
    startlog::stage("duty 13 housekeeping, duty 11 store");
    // Duty 6's spawn door reads duty 10's capacity facts from duty 10's resident reading (held before the front listens).
    // Duty 10's board reads duty 2's seat verdicts (its live column) and duty 8's task fold (held rows, priorities).
    // Duty 8's `release --stale` reads duty 2's seat-domain holder liveness reader (never a `/proc` argv walk).
    // Tasks calls the seat liveness reader; the reverse edge for a rename must be weak.
    let rename_tasks = Arc::new(std::sync::OnceLock::new());
    let settings_duty = Arc::new(match fab_home_override {
        Some(fab_home) => fleetd_store::SettingsDuty::with_homes(global, Some(fab_home)),
        None => fleetd_store::SettingsDuty::new_at(global, state_root),
    });
    let mut seams = rename_seams::production(global, state_root, chat_dir);
    seams.moves = Some(rename_seams::moves(Arc::clone(&rename_tasks), Arc::clone(&settings_duty)));
    let lead_handoff_settings = Arc::clone(&settings_duty);
    let lane_running: Arc<std::sync::OnceLock<fleetd_planner::RunningReader>> = Arc::default();
    let wall_lanes_running = Arc::clone(&lane_running);
    let wall_lanes_root = global.to_path_buf();
    let (shared_helper_census, carried_claude_rows) = fleetd_planner::census::helper_census_with_carried(global);
    fleetd_tasks::lane_census::bind_claude_census(global, Arc::clone(&carried_claude_rows));
    let carried_running = Arc::clone(&lane_running);
    let carried_census = Arc::new(Arc::clone(&carried_claude_rows));
    let carried_root = global.to_path_buf();
    let carried_state = state_root.to_path_buf();
    let carried: fleetd_planner::planlead::Carried = Arc::new(move |seat: &str| {
        let now = fleetd_infra::time::now_epoch();
        let running_cb = carried_running.get();
        let owners = fleetd_tasks::resident::lanefill::active_helper_owners_for_seat_with_census(
            &carried_root,
            &carried_state,
            seat,
            now,
            running_cb.map(|r| r.as_ref() as &fleetd_tasks::lane_census::Running<'_>),
            Some(carried_census.as_ref()),
        )?;
        Ok(owners.keys().cloned().collect())
    });
    let lane_doors: fleetd_seats::duty::LaneRows = Arc::new(
        move |seat: &str| wall_seat_lane_rows(&wall_lanes_root, &wall_lanes_running, seat),
    );
    let seats = Arc::new(
        seats_duty(global, state_root, chat_dir)
            .with_helper_census(shared_helper_census)
            .with_rename_seams(seams)
            .with_lane_rows(Arc::clone(&lane_doors))
            .with_lead_handoff(Arc::new(move |caps, who, args, check_target| {
                lead_handoff::seat_lead_handoff(&lead_handoff_settings, caps, who, args, check_target)
            })),
    );
    startlog::stage("duty 2 seats");
    let profile_seats = Arc::downgrade(&seats);
    settings_duty.bind_seat_said(Box::new(move |seat, key| profile_seats.upgrade().map_or_else(Vec::new, |s| s.profile_said(seat, key))));
    let area_global = global.to_path_buf();
    let area_state_root = state_root.to_path_buf();
    settings_duty.bind_area_keeper(Arc::new(move |seat, area| {
        let realms = fleetd_seats::realms::Realms {
            global: &area_global,
            state_root: &area_state_root,
            chat_dir: None,
            setting: &|_| None,
            now: fleetd_infra::time::now_epoch(),
        };
        realms.keeps_area(seat, area)
    }));
    settings_duty.admit_keyless_reads();
    let holder_live = Arc::clone(&seats);
    let verdict_of = Arc::clone(&seats);
    let verdict_batch = Arc::clone(&seats);
    let owner_notifier: Arc<dyn fleetd_tasks::owner::OwnerNotifier> =
        Arc::new(FrontOwnerNotifier { global: global.to_path_buf() });
    let review_seats = Arc::clone(&seats);
    let review_root = global.to_path_buf();
    // The lane-capacity sample's pace and the review picks' modes read duty 10's held reading, made below (the same late
    // binding as `lane_running`).
    let planner_cell: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>> = Arc::default();
    let tasks = Arc::new(
        fleetd_tasks::Tasks::open(global)
            .with_land_bench(Arc::new(move |author, tip, held| {
                fleetd_chat::meld::review::land_bench(&fleetd_chat::settings::Settings::new(&review_root),
                    &review_seats.seat_reads()?, author, tip, held)
            }))
            .with_seat_rations(seat_rations(global, Arc::clone(&planner_cell)))
            .with_own_reads({
                let seats = Arc::clone(&seats);
                Arc::new(move |seat: &str| seats.own_reads(seat))
            })
            .with_chat(Box::new(fleetd_chat::owner_cards::StoreChat::new(chat_dir, state_root).with_settings_root(global)))
            .with_owner_notifier(Arc::clone(&owner_notifier))
            .with_card_reader({
                let (g, sr) = (global.to_path_buf(), state_root.to_path_buf());
                Arc::new(move |route: &str, system: &str, user: &str| {
                    fleetd_actuators::superfan::ask_step_in_route(&g, &sr, route, system, user, 600).map(|reply| reply.text)
                })
            })
            .with_custody_domain(state_root, chat_dir)
            .with_holder_liveness(Arc::new(move |holder: &str, session: Option<&str>| {
                // The answer frees a lease: never the cached walk.
                holder_live.holder_liveness_now(holder, session)
            }))
            .with_seat_state(Arc::new(move |seat: &str| {
                verdict_of.verdicts_now(&[seat.to_owned()]).remove(seat).and_then(Result::ok)
            }))
            .with_seat_states(Arc::new(move |names: &[String]| {
                // The daily sweep moves rows off a seat this reads Gone.
                verdict_batch
                    .verdicts_now(names)
                    .into_iter()
                    .map(|(k, v)| (k, v.ok()))
                    .collect()
            })),
    );
    rename_tasks.set(Arc::downgrade(&tasks)).map_err(|_| "rename task fold already bound".to_owned())?;
    seats.bind_seed_readers(seed_row_reader(chat_dir, state_root, global), seed_task_reader(Arc::downgrade(&tasks)));
    seats.bind_open_rows(seed_open_rows_reader(Arc::downgrade(&tasks)));
    startlog::stage("duty 8 tasks");
    let (fold, root, switch_root, wall_root) = (Arc::clone(&tasks), global.to_path_buf(), global.to_path_buf(), global.to_path_buf());
    let task_rows: fleetd_seats::healthtick::RowsFn = Arc::new(move || {
        fold.task_rows(&fleetd_tasks::settings::Settings::load(&root)?)
    });
    let owner_phone = notify_push(global, state_root);
    let health = fleetd_seats::healthtick::Bindings {
        phone: Some(Arc::new(move |title: &str, body: &str| phone_owner(&owner_phone, title, body))),
        tasks: Some(Arc::clone(&task_rows)),
        stood_down: Some(stood_down_reader()),
        dialog: Some(Arc::new(move || fleetd_planner::autoswitch::dialog_debt(&switch_root))),
        api_wall: Some(Arc::new(move |state, why, seat, now| {
            fleetd_planner::proxywall::wall_clause_at(&wall_root, state, why, seat, now)
        })),
        tell: Some(landtell::bones(chat_dir, state_root)),
        ..Default::default()
    };
    fleetd_seats::healthtick::mount(&bones, Arc::clone(&seats), health).map_err(|e| format!("duty 2 seat-health: {e}"))?;
    fleetd_seats::waketick::mount(&bones, Arc::clone(&seats)).map_err(|e| format!("duty 2 seat-wake: {e}"))?;
    tasks.warm_start();
    // Warm the chat owed index off the bones clock thread alongside tasks so the first outbound obligation check
    // does not pay cold multi-room scanning on the clock thread.
    if held {
        let warm_store = fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global);
        let _ = std::thread::Builder::new()
            .name("fleetd-owed-warm".into())
            .spawn(move || fleetd_infra::dutyio::fold("fleetd-owed-warm", || fleetd_chat::pending::warm_owed_index(&warm_store)));
    }
    // What the landing systems wrote, as its watch reads it once a minute; every reader below shares that one read.
    let stands = fleetd_gates::watch::stand::Held::default();
    bnw(&bones, &tasks, global, state_root, chat_dir, &stands)?;
    let fleet_setting = residentpasses::Setting::from_duty(Arc::clone(&settings_duty));
    let shared_precompute_homes = fleetd_bones::precompute::SharedHomes::default();
    precompute::latch_with_homes(
        &bones,
        global,
        Arc::clone(&seats),
        &fleet_setting,
        landtell::bones(chat_dir, state_root),
        shared_precompute_homes.clone(),
    )
    .map_err(|e| format!("duty 5 latch source: {e}"))?;
    let pass_roots = residentpasses::Roots { global: global.to_path_buf(), state_root: state_root.to_path_buf(), chat_dir: chat_dir.to_path_buf(), seats: Arc::clone(&seats), push: residentpasses::owner_push_door(global) };
    residentpasses::mount(&bones, &pass_roots, &fleet_setting, Arc::clone(&tasks))?;
    residentpasses::mount_gc_pass(&bones, Arc::clone(&housekeeping))?;
    residentpasses::mount_unshown_pass(&bones, global, state_root)?;
    residentpasses::mount_tierguard_pass(&bones, Arc::clone(&housekeeping), Arc::clone(&settings_duty), fleet_setting.clone())?;
    {
        let leftovers_setting_src = fleet_setting.clone();
        let leftovers_setting: fleetd_housekeeping::leftovers::Setting =
            Arc::new(move |key: &str| leftovers_setting_src.value(key));
        let leftovers_panes: Option<Arc<dyn fleetd_housekeeping::leftovers::PaneSource>> =
            phase::own_release_root().is_some().then(|| {
                Arc::new(fleetd_housekeeping::leftovers::SeatsPaneSource::new(
                    housekeeping.global_dir().to_path_buf(),
                    state_root.to_path_buf(),
                    Arc::clone(&leftovers_setting),
                )) as Arc<dyn fleetd_housekeeping::leftovers::PaneSource>
            });
        fleetd_housekeeping::leftovers::mount(
            &bones,
            housekeeping.global_dir().to_path_buf(),
            leftovers_setting,
            landtell::bones(chat_dir, state_root),
            leftovers_panes,
        )?;
    }
    chatkeep::mount(&bones, global, chat_dir, state_root)?;
    seat_bodies(&bones, &seats, &tasks, global, state_root, chat_dir, seat_lands_reader)?;
    let signin_fab = fab_home_override.map(Path::to_path_buf).unwrap_or_else(|| fleetd_gates::land::duty::homes(global).1);
    mount_custody_outbox(&bones, &tasks, signin_notice(Arc::clone(&tasks), global, signin_fab, state_root, chat_dir))?;
    mount_wall_turns(&bones, &seats, &fleet_setting, chat_dir, state_root)?;
    mount_wall_door(&bones, &seats, task_rows, global, &fleet_setting, chat_dir, state_root)?;
    {
        let seats = Arc::clone(&seats);
        let members: fleetd_tasks::wallhandoff::Members = Arc::new(move || seats.records());
        fleetd_tasks::wallhandoff::mount(&bones, Arc::clone(&tasks), members, state_root.join("seats"))
            .map_err(|e| format!("duty 10 wall-custody-handoff: {e}"))?;
    }
    startlog::stage("duty 2, 8 resident mounts (seat health, wake, bnw, resident passes, custody, walls)");
    let unhanded = Arc::new(fleetd_tasks::work::unhanded::Unhanded::default());
    let width = std::sync::Arc::new(
        fleetd_planner::width::Width::new(
            global,
            Some(width_rows(&tasks, global)),
            Some(bones.poster()),
            Some(landtell::bones(chat_dir, state_root)),
        )
        .with_hook_tasks(width_rows_hook(&tasks, global))
        .with_asks({
            let tasks = Arc::clone(&tasks);
            Arc::new(move |seat: &str, at: f64| fleetd_tasks::books::fresh_acts(&tasks, seat, at))
        })
        .with_old_lanes({
            let (tasks, unhanded, doors) = (Arc::clone(&tasks), Arc::clone(&unhanded), landdoor::Doors::new(global));
            Arc::new(move || {
                if let Err(why) = unhanded.look(&tasks, &|root| doors.of(root)) {
                    eprintln!("unhanded lanes not read: {why}");
                }
                fleetd_tasks::work::old::clauses(&tasks)
            })
        }, {
            let tasks = Arc::clone(&tasks);
            Arc::new(move |seat: &str| fleetd_tasks::work::old::worked_at(tasks.root(), seat))
        })
        .with_once({
            let tasks = Arc::clone(&tasks);
            Arc::new(move |seat: &str| unhanded.take(tasks.root(), seat))
        }),
    );
    // Duty 9's `fleet beacons` census reads duty 2's process census, register, state facts and waiter proofs.
    let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(Arc::clone(&seats), global, state_root, Path::new("/proc")));
    let retire_hk = Arc::clone(&housekeeping);
    let row_tasks = Arc::downgrade(&tasks);
    // The rooms other homes keep and a line of ours joined: the lines fill it (roomlines), his Chat page reads it.
    let joined = fleetd_line::Joined::new(global);
    let chat = Arc::new(
        fleetd_chat::ChatDuty::new(chat_dir, state_root)
            .with_settings_root(global)
            .with_census(Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>, Path::new("/proc"))
            .with_pane(Arc::new(residentpasses::PostPaneSeams::new(pass_roots.clone(), fleet_setting.clone())))
            .with_rows(Arc::new(move |id: &str| {
                let row = row_tasks.upgrade()?.row_nonblocking(id).ok().flatten()?;
                Some(serde_json::Value::Object((*row).clone()))
            }))
            .with_retire_rooms(Arc::new(move |args: &[&str]| {
                let out = retire_hk.serve_retire_rooms(args);
                fleetd_infra::duty::CliAnswer {
                    lines: if out.stdout.is_empty() { Vec::new() } else { out.stdout.lines().map(str::to_owned).collect() },
                    notes: if out.stderr.is_empty() { Vec::new() } else { out.stderr.lines().map(str::to_owned).collect() },
                    rc: out.rc,
                }
            }))
            .with_joins({
                let (global, state_root) = (global.to_path_buf(), state_root.to_path_buf());
                Arc::new(move |call, words| projects::room::serve(&state_root, &global, call, words))
            })
            .with_shared(shared_home(chat_dir, state_root, global).map(|home| Arc::new(fleetd_chat::fleets::Shared::new(home, state_root).with_joined(joined.clone())))),
    );
    // Tasks already holds seat readers. A weak edge avoids keeping the resident alive through its own review view.
    let (review_tasks, repo_tasks) = (Arc::downgrade(&tasks), Arc::downgrade(&tasks));
    chat.bind_review_view(&seats, Arc::new(move |select| {
        review_tasks.upgrade().ok_or("the task resident is gone")?.with_review_rows(select)
    }), Arc::new(move |project, sha| {
        repo_tasks.upgrade().ok_or("the task resident is gone")?.project_holds_commit(project, sha)
    }));
    chat.bind_expert_chat(&seats);
    let waiting = Arc::downgrade(&chat);
    seats.bind_waiting_asks(Arc::new(move |seat: &str| {
        Ok(waiting.upgrade().ok_or("the chat duty is gone")?.open_asks(seat)?.into_iter().map(|a| fleetd_seats::duty::WaitingAsk {
            room: (!a.room.starts_with(fleetd_chat::store::DM_PREFIX)).then_some(a.room), id: a.id, from: a.from, at: a.at.unwrap_or(0), seen: a.seen,
        }).collect())
    }));
    let (out_chat, out_seats, out_tasks) = (Arc::clone(&chat), Arc::clone(&seats), Arc::downgrade(&tasks));
    let out_settle = Arc::clone(&chat);
    fleetd_seats::standin::mount(&bones, Arc::clone(&seats), fleetd_seats::standin::Doors {
        after_min: Arc::new(|| fleetd_seats::standin::STAND_IN_AFTER_MIN),
        asks: Arc::new(move |seat: &str| {
            let rows = out_tasks.upgrade().ok_or("the task resident is gone")?.next_of(seat, fleetd_store::time::now())?;
            Ok(out_chat.open_asks(seat)?.into_iter().map(|a| (a.room, format!("{} from {}", a.id, a.from)))
                .chain(rows.into_iter().map(|(project, id)| (project, format!("{id} of {seat}")))).collect())
        }),
        verdict: Arc::new(move |seat: &str| out_seats.verdicts(&[seat.to_owned()]).remove(seat)?.ok()),
        settle: Arc::new(move |room: &str, seat: &str, opening: &[String]| {
            out_settle.withdraw_machine_asks(room, landtell::BONES, seat, opening, "stand-in ended; nothing left to answer (fleet, task/26405)").map(drop)
        }),
    })?;
    let width_half = std::sync::Arc::clone(&width);
    let lanefill_planner: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>> = Arc::default();
    // Lane-fill's extra helpers wait on the stack look's held hub gauges, mounted below.
    let stack_cell: Arc<std::sync::OnceLock<fleetd_bones::stack_pass::look::Held>> = Arc::default();
    let lane_census = light_lane_census(global, Arc::clone(&seats), Arc::clone(&lane_running));
    let promise_sample = readiness::Sample::default();
    let (last_rows, lane_fill) = duty8_resident(&bones, &tasks, promise_sample.clone(), Arc::clone(&owner_notifier), &seats, global, state_root, &chat, &fleet_setting, Arc::clone(&lane_census), Arc::clone(&lane_running), Arc::clone(&lanefill_planner), Arc::clone(&planner_cell), Arc::clone(&stack_cell), Some(carried_claude_rows), Some(std::sync::Arc::new(move |ctx| {
        fleetd_planner::width::produce(&width_half, ctx)
    })))?;
    resident(&bones, global, state_root, chat_dir, &fleet_setting)?;
    frictionpass::mount(&bones, global, state_root, chat_dir, Arc::clone(&tasks), fleet_setting.clone())?;
    let recovery_bones = Arc::clone(&bones);
    let recovery_reader: fleetd_actuators::obligation_digest::RecoveryReader = Arc::new(move || {
        Ok(fleetd_actuators::obligation_digest::obligation_rows(&recovery_bones.held_obligations()))
    });
    pushes(&bones, global, &tasks)?;
    outbound(&bones, global, chat_dir, state_root, Some(last_rows))?;
    mount_duty11_bodies(&bones, global, state_root)?;
    startlog::stage("duty 8, 10 resident (width, idle seat, pushes, outbound)");
    // Duty 10's resident asks duty 2's process census which memo-less seats are gone; its free-slots memo
    // writer adopts seats from that census, reads a seat's project from the chat roster, and files each harness's session
    // where duty 2's census reads it.
    let (fold, verdicts, programs, census) = (Arc::clone(&tasks), Arc::clone(&seats), Arc::clone(&seats), Arc::clone(&seats));
    let helper_panes = Arc::clone(&seats);
    let (starts_root, starts_setting) = (global.to_path_buf(), fleet_setting.clone());
    let accounts = Arc::clone(&seats);
    let guest_nodes = Arc::clone(&seats);
    let (pull_fold, digest_fold) = (Arc::clone(&tasks), Arc::clone(&tasks));
    let owner_push = notify_push(global, state_root);
    let owed_chat = Arc::clone(&chat);
    let beacons_reader = chat.beacon_reader(Arc::clone(&census_reads));
    let dispatch_tasks = Arc::clone(&tasks);
    let autoswitch_seams = Arc::new(
        AutoswitchSeams::new(Arc::clone(&seats))
            .with_chat(chat_dir, state_root, fleet_setting.clone())
            .with_asks(Arc::clone(&chat))
            .with_owner_push(Arc::clone(&owner_push))
            .with_orca_agy(),
    );
    let makers_tasks = Arc::clone(&tasks);
    let full_rows_tasks = Arc::clone(&tasks);
    let lead_tasks = Arc::clone(&tasks);
    let roof_stack = Arc::clone(&stack_cell);
    let planner = Arc::new(fleetd_planner::Planner::with(global, fleetd_planner::board::Sources {
        // The computer a guest seat runs on, read off its own gate file (duty 2), for the board's live why.
        live_node: Some(Arc::new(move |names: &[String]| {
            names.iter().map(|seat| (seat.clone(), guest_nodes.guest_node(seat))).collect()
        })),
        live: Some(Arc::new(move |names: &[String]| verdicts.verdicts(names))),
        // Each board hands the fold its filter, so only the rows it reads are copied (the held, owned or ranked rows).
        tasks: Some(Arc::new(move |select: &fleetd_tasks::Select<'_>| fold.select(|pick| select(pick)))),
        dispatch: Some(Arc::new(move || dispatch_tasks.with_dispatch_rows(|rows| {
            // Match hookless::dispatch_rows, including its legacy missing-status default. Do not copy closed history.
            rows.values().filter(|r| matches!(r["status"].as_str(), None | Some("open" | "held"))).cloned().collect()
        }))),
        owed: Some(Arc::new(move |names: &[String]| owed_chat.owed_counts(names))),
        beacons: Some(beacons_reader),
        program: Some(Arc::new(move |names: &[String]| programs.programs(names))),
        helpers: Some(Arc::new(move |seat: &str| {
            fleetd_seats::duty::headless_helpers_of(&helper_panes, seat, &starting_rows(&starts_root, seat, start_bound_s(&starts_setting)))
        })),
        accounts: Some(Arc::new(move |names: &[String]| accounts.running_accounts(names))),
        rows: Some(Arc::new(move || census.live_rows())),
        chat_dir: Some(chat_dir.to_path_buf()),
        sessions_dir: Some(state_root.to_path_buf()),
        autoswitch: Some(autoswitch_seams),
        pull: Some(Arc::new(move |n: usize| pull_fold.pull(n))),
        digest: Some(Arc::new(move || digest_fold.custody_digest(30))),
        fill: Some(lane_fill),
        hub_roof: Some(Arc::new(move || hub_roof(roof_stack.get(), fleetd_infra::time::now_epoch()))),
        makers: Some(Arc::new(move |ids: &[String]| makers_tasks.makers(ids).unwrap_or_default())),
        full_rows: Some(Arc::new(move |ids: &[String]| full_rows_tasks.full_rows(ids))),
        lands: Some(lands_reader),
        lead_of: Some(Arc::new(move |project: &str| lead_tasks.lead_now(project))),
        carried: Some(carried),
    })
    .with_settings(Arc::clone(&settings_duty))
    .with_codex_budget(
        phase::own_release_root().is_some(),
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from),
    ));
    // Duty 8's `fleet q lanes` prints the lane board from duty 10's ONE census reader (`subagents.live`'s own), so the two
    // instruments never disagree about one table. Bound late: duty 8 may not depend on duty 10 (planner->bones, hooks->tasks
    // is a cycle), so the closure is handed across at the composition.
    tasks.with_lanes_reader(planner.lanes_reader());
    tasks.with_slot_budget_reader(slot_budget_reader(&planner));
    let plan_duty = Arc::downgrade(&planner);
    tasks.with_plan_answer(Arc::new(move |args: &[String]| match plan_duty.upgrade() {
        Some(planner) => planner.plan_owner(args),
        None => fleetd_infra::duty::CliAnswer::refuse(1, "fleet plan: the planner duty has stopped; nothing ran".into()),
    }));
    let _ = lane_running.set(planner.running_reader());
    let _ = lanefill_planner.set(Arc::clone(&planner));
    let _ = planner_cell.set(Arc::clone(&planner));
    tasks.with_lane_grader(full_lane_grader(global, Arc::clone(&lane_running)));
    tasks.with_pid_namer(planner.pid_namer());
    // `fleet q pieces` (duty 7's estate read): fleet pieces' list through duty 7's own argv path, mounted here because
    // the front is the one crate holding both duty 7 (fleetd-release) and duty 5's clock (fleetd-bones).
    bones
        .project("pieces", 7, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: "the shipped pieces and this fleet's settings over them: fleet pieces list [show PIECE]".into(),
            body: Box::new(fleetd_release::pieces::PiecesProjection::new(global.to_path_buf())),
        })
        .map_err(|e| format!("duty 7 pieces: {e}"))?;
    let (trace_seats, homes_at) = (Arc::clone(&seats), global.to_path_buf());
    bones
        .mount_trace(fleetd_bones::trace::Sources {
            seats: Some(Arc::new(move || {
                trace_seats.claude_sessions().into_iter().map(|(seat, (ids, _))| (seat, ids.into_iter().collect())).collect()
            })),
            homes: Some(Arc::new(move || {
                let s = fleetd_planner::settings::Settings::load(&homes_at).unwrap_or_else(|_| fleetd_planner::settings::Settings::empty());
                fleetd_seats::home::config_homes(&s.words("seatconfig.claude_homes"), homes_at.parent().unwrap_or(&homes_at))
            })),
            chat_dir: Some(chat_dir.to_path_buf()),
            lane: fleetd_chat::store::seat_key,
        })
        .map_err(|e| format!("duty 5 trace: {e}"))?;
    // Duty 10's vendor-usage pass on duty 5's clock: it writes the meter's record and states the walls it reads, first
    // vendorread.first_s after mount and then on its poll. It watches no file: it is the record's writer.
    bones
        .mount("timer:pass:vendor-usage", fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_planner::vendorread::Pass::first_in(global)),
            at_start: false,
            doc: fleetd_planner::vendorread::PASS_DOC.to_owned(),
            body: Box::new(fleetd_planner::vendorread::Pass::new(global)),
        })
        .map_err(|e| format!("duty 10 vendor-usage: {e}"))?;
    let mut wall_pass = fleetd_planner::proxywall::WallPass::new(global)
        .with_page(wall_page(&fleet_setting, &seats, chat_dir, state_root));
    if let Some(shared_fold) = seats.api_fold() {
        wall_pass = wall_pass.with_fold(shared_fold);
    }
    bones
        .mount("timer:pass:proxy-dead-wall", fleetd_bones::clock::Mount {
            inputs: vec![
                fleetd_bones::clock::Input::File(fleetd_planner::proxywall::ledger_path(global)),
                fleetd_bones::clock::Input::File(fleetd_planner::proxywall::stamp_path(global)),
            ],
            due_in: None,
            at_start: true,
            doc: fleetd_planner::proxywall::PASS_DOC.to_owned(),
            body: Box::new(wall_pass),
        })
        .map_err(|e| format!("duty 10 proxy-dead wall: {e}"))?;
    usage_passes(&bones, global, &seats, landtell::bones(chat_dir, state_root), landtell::bones_room(chat_dir, state_root), Arc::clone(&owner_push))?;
    let agy_first = fleetd_planner::settings::Settings::load(global).ok().and_then(|s| s.number("autoswitch.agy_usage_first_s")).unwrap_or(60.0);
    let agy_seats = Arc::clone(&seats);
    // The agents' records and processes: what says an agy account nobody draws on (its old reading then stands).
    let agy_held = Arc::new(AutoswitchSeams::new(Arc::clone(&seats)));
    let agy_orca = Arc::new(move |argv: &[String], _env: &[(String, String)], cwd: &Path, timeout_s: f64| {
        orca_exec_via_seats(&agy_seats, argv, cwd, timeout_s)
    });
    bones
        .mount("timer:pass:agy-usage", fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(agy_first.max(1.0))),
            at_start: false,
            doc: fleetd_planner::agymeter::PASS_DOC.to_owned(),
            body: Box::new(fleetd_planner::agymeter::Pass::new(global, Arc::new(fleetd_planner::agymeter::exec_bounded))
                .with_orca(agy_orca)
                .with_seats(agy_held)),
        })
        .map_err(|e| format!("duty 10 agy-usage: {e}"))?;
    bones
        .mount(fleetd_planner::moneyread::PASS_ID, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(45.0)),
            at_start: false,
            doc: fleetd_planner::moneyread::PASS_DOC.to_owned(),
            body: Box::new(fleetd_planner::moneyread::Pass::new(global, Arc::new(fleetd_planner::moneyread::curl_send))),
        })
        .map_err(|e| format!("duty 10 moneyread: {e}"))?;
    startlog::stage("duty 10 planner and its passes (vendor-usage, proxy-dead wall, usage, agy-usage, moneyread)");
    let cost_sessions = Arc::clone(&seats);
    // Agent-cost keeps its existing handled-or-held success semantics.
    let push: fleetd_planner::Push = Arc::new(move |body, kind, source, title| owner_push(body, kind, source, title).0.rc == 0);
    let lead_fold = Arc::clone(&tasks);
    let (fleet_home, default_fab_home) = fleetd_gates::land::duty::homes(global);
    let fab_home = fab_home_override.map(Path::to_path_buf).unwrap_or(default_fab_home);
    let proj_bones = Arc::clone(&bones);
    let proj_fab_global = fab_home.join("_global");
    tasks.with_projections_reader(Arc::new(move || Ok(proj_bones.projections_inventory(&proj_fab_global))));
    let (forgotten_projection, forgotten_authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let seams = fleetd_planner::Seams {
        sessions: Some(Arc::new(move || {
            let mut by_session = std::collections::BTreeMap::new();
            for (seat, (sessions, _home)) in cost_sessions.claude_sessions() {
                for session in sessions {
                    by_session.insert(session, seat.clone());
                }
            }
            by_session
        })),
        lead: Some(escalation_at(fleet_home, fab_home.clone())),
        tell: Some(landtell::bones(chat_dir, state_root)),
        push: Some(push),
        tasks: Some(width_rows(&tasks, global)),
        // Borrowed work names the authored lander. Only planlead's messages substitute a stand-in.
        lead_of: Some(Arc::new(move |project: &str| lead_fold.project_lead(project))),
        notice_post: Some(landtell::proxywatch_post(chat_dir, state_root)),
        trunk: Some(planlead_trunk(global)),
        hand: Some(row_hand(&tasks, state_root, global)),
        forgotten: Some(Arc::new(move |project: &str| forgotten_project(&forgotten_projection, &forgotten_authored, project))),
    };
    for (id, body) in planner.bodies(seams.clone()) {
        bones.mount(id, body).map_err(|e| format!("duty 10 {id}: {e}"))?;
    }
    planner.keep_width(&bones, width).map_err(|e| format!("duty 10 width: {e}"))?;
    startlog::stage("duty 10 bodies and width");
    // Duty 6 hands each seat's served event to duty 10's memo writer, with the hook process's parent read while it waits.
    let memos = Arc::clone(&planner);
    let observer: fleetd_hooks::Observer = Arc::new(move |o: fleetd_hooks::Observed| {
        memos.note(fleetd_planner::seatlive::Note {
            harness: o.hook_pid.and_then(fleetd_planner::seatlive::harness_of),
            seat: o.seat,
            event: o.event,
            payload: {
                let mut payload = o.payload.heading();
                let given = o.payload.get("tool_input").and_then(|given| given.get("resume")).and_then(serde_json::Value::as_str);
                if given.is_some_and(|id| !id.trim().is_empty()) {
                    payload.insert(fleetd_planner::seatlive::WAKES.to_owned(), true.into());
                }
                payload
            },
            refused: o.refused,
        })
    });
    let kicker = Arc::clone(&planner);
    let event_observer: fleetd_hooks::EventObserver = Arc::new(move |event, payload| {
        kicker.note_event(event, payload);
    });
    // Duty 6's SessionStart joins an enrolled seat through duty 9's native join, resolving its key in the identities the
    // front proves callers against (the server's own files under the state root).
    // Before binding the socket on a rebooted live bus, restore rooms from the disk journal synchronously;
    // a restore that cannot finish fails startup loudly rather than serving an empty wiped bus.
    if fleetd_chat::rotate_flush::is_live_bus(chat_dir) {
        if let Some(r) = fleetd_chat::rotate_flush::ensure_boot_restored(chat.store()).map_err(|e| format!("duty 9: {e}"))? {
            eprintln!(
                "fleetd chat: boot restore put back {} rooms ({} rows); cursors put on the restored files: {} after their row, {} at the start, {} moved down, {} back to the start (their row did not come back), {} wake cursors after the restore marker (the restored rows ring no one)",
                r.rooms_restored, r.rows_restored, r.cursors_reanchored, r.cursors_at_start, r.cursors_shifted, r.cursors_rewound, r.cursors_wake_at_marker
            );
            if r.cursors_unreadable > 0 {
                eprintln!(
                    "fleetd chat: boot restore: {} cursor files would not read and stand where the keep put them (seats the restore could not place): {}",
                    r.cursors_unreadable,
                    r.cursors_unreadable_paths.join(", ")
                );
            }
        }
    }
    // Duty 9's attended beacon pass reads that same census (its wait plane a wake path) for the DEAF wake.
    residentpasses::mount_chat_flush(&bones, global, Arc::clone(&chat))?;
    residentpasses::mount_beacon_pass(&bones, &residentpasses::Roots { global: global.to_path_buf(), state_root: state_root.to_path_buf(), chat_dir: chat_dir.to_path_buf(), seats: Arc::clone(&seats), push: residentpasses::owner_push_door(global) }, Arc::clone(&chat), &fleet_setting, Some(landtasks::review_reroute(global, state_root, Arc::clone(&tasks))))?;
    residentpasses::mount_stall_watch(&bones, Arc::clone(&chat))?;
    roomlines::mount(&bones, global, state_root, Arc::clone(&chat), chat_dir, fleet_setting.clone(), joined)?;
    sharedpush::mount(&bones, global, state_root, Arc::clone(&chat))?;
    // Duty 4's land service with every door the front binds: its conflict refusals told through duty 9, its lane
    // receipts and gate CPU read from duty 3's job records, its meter's band rows filed through duty 8, and the red
    // cap's cure claims read from the custody ledger `fab work claim` writes.
    let land_registry = Arc::clone(&store);
    let land = Arc::new(
        fleetd_gates::land::LandDuty::new(global)
            .with_repo_binding(move |project, repo| land_registry.bound_land_root(project, repo))
            .with_estate_pair({
                let state_root = state_root.to_path_buf();
                move |project, repo| identity_scope(&state_root).ok().flatten().is_some_and(|own| own.0 == project && own.1 == repo)
            })
            .with_seal(landtell::seal(state_root))
            .with_release_tree(phase::own_release_root())
            .with_room_post(landtell::room_post(chat_dir, state_root))
            // Duty 9's close of a landed change's open [ACT] rows through fleetd-chat's own ack op (landtell::act_close).
            .with_act_close(landtell::act_close(chat_dir, state_root, global))
            .with_holds(break_glass::holds(global.to_path_buf()))
            .with_claims_root(global)
            .with_tasks(landtasks::tasks(global, state_root, Arc::clone(&tasks))),
    );
    residentpasses::mount_land_told(&bones, Arc::clone(&land))?;
    let eval = Arc::new(fleetd_gates::evalstatus::EvalDuty::new(global)?);
    startlog::stage("duty 9 chat and beacons, duty 4 land");
    let moves = land_watch(&bones, global, chat_dir, state_root, &land, &stands)?;
    let resume_slot: Arc<std::sync::OnceLock<fleetd_bones::flips::Resume>> = Arc::default();
    let resume_forward = {
        let slot = Arc::clone(&resume_slot);
        Arc::new(move |key: &str| match slot.get() {
            Some(f) => f(key),
            None => format!("{key}: incident watch not bound yet"),
        }) as fleetd_bones::flips::Resume
    };
    let flips_handle = flips(&bones, global, &moves, Some(resume_forward))?;
    rollout(&bones, &moves)?;
    bones
        .mount(sharedff::PASS, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(sharedff::first(global)),
            at_start: false,
            doc: sharedff::PASS_DOC.to_owned(),
            body: Box::new(sharedff::Tick::new(global, phase::own_release_root(), {
                let (chat_dir, state_root) = (chat_dir.to_path_buf(), state_root.to_path_buf());
                Box::new(move |text: &str, key: &str| {
                    if let Err(e) = fleetd_housekeeping::post_machine(&chat_dir, &state_root, "alerts", sharedff::SENDER, text, Some(key)) {
                        eprintln!("fleetd: shared-ff: the dead lock's chat row was not written: {e}");
                    }
                })
            })),
        })
        .map_err(|e| format!("duty 1 shared-ff: {e}"))?;
    let waits_setting = fleet_setting.clone();
    let waits_stands = Arc::clone(&stands);
    fleetd_bones::waits::mount(
        &bones, &fab_home.join("_global"),
        Box::new(move |key| waits_setting.value(key)),
        Box::new(move |now| fleetd_bones::clock::hold(&waits_stands).waits(now)),
        lane_census,
    ).map_err(|e| format!("duty 5 waits: {e}"))?;
    let (session_start, signed_chat) = sessionseam::seam(global.to_path_buf(), state_root.to_path_buf(), Arc::clone(&chat));
    sessionseam::bind_starts(&seats, global, &session_start);
    let hooks = Arc::new(fleetd_hooks::HooksDuty::open_composed(
        global,
        phase::own_release_root().as_deref(),
        Some(chatseam::seam(Arc::clone(&chat))),
        Some(session_start),
        planner.facts(),
    )
    .map_err(|e| format!("duty 6: {e}"))?
    .at_state_root(state_root)
    .with_friction_tasks(Arc::clone(&tasks))
    .with_lands(shared_lands)
    .with_friction_seams(fleetd_hooks::friction::FrictionSeams {
        task_op: Some(landtasks::friction_task_op(global, state_root, Arc::clone(&tasks))),
        room_post: Some(landtell::friction_post(chat_dir, state_root)),
    })
    .with_observer(observer)
    .with_event_observer(event_observer)
    .with_aftlog_judge({
        let (g, sr) = (global.to_path_buf(), state_root.to_path_buf());
        Arc::new(move |route: &str, prompt: &str| fleetd_actuators::superfan::ask_route(&g, &sr, route, prompt))
    })
    // Structured v2 step-in alignment judge for `repeat.alignment_model` `seat:`/`router:` routes through the seat's own
    // local proxy (preserving one-count-per-card accounting while sending separate system/user, temperature 0,
    // max_tokens 80, thinking off, and recording server token usage in second-time.jsonl).
    .with_alignment_judge({
        let (g, sr) = (global.to_path_buf(), state_root.to_path_buf());
        Arc::new(move |route: &str, system: &str, user: &str, max_tokens: u64| {
            let reply = fleetd_actuators::superfan::ask_step_in_route(&g, &sr, route, system, user, max_tokens)?;
            let usage = reply.response.as_ref().map(|doc| fleetd_hooks::secondtime::StepInUsage::from_response(doc, reply.wall_ms));
            Ok((reply.text, usage))
        })
    })
    .with_slice_turn(Arc::new(|global: &Path, payload: &serde_json::Map<String, serde_json::Value>, settings: &std::collections::BTreeMap<String, serde_json::Value>, at: f64| {
        fleetd_actuators::slice::slice_turn(global, fleetd_actuators::slice::PLAIN_RULES, payload, settings, at).map(drop)
    }))
    .with_friction_wake(Arc::new(|global: &Path, settings: &std::collections::BTreeMap<String, serde_json::Value>, at: f64| {
        fleetd_actuators::slice::friction_catch_up(global, settings, at).map(drop)
    })));
    let compact_state_root = state_root.to_path_buf();
    seats.bind_hook_compact(Arc::new(move |global_dir, settings, environ, payload, seat, post_compact| {
        fleetd_hooks::powercompact::hook_compact(
            Some(&compact_state_root),
            global_dir,
            settings,
            environ,
            payload,
            seat,
            post_compact,
        )
    }));
    // Duty 11's `fleet map` index reads the same task union through the MapTasks seam (implemented on
    // Tasks in fleetd-tasks, which depends on fleetd-store — never the reverse).
    let map_tasks: Arc<dyn fleetd_store::map_index::MapTasks> = tasks.clone();
    let map = fleetd_store::MapDuty::new(
        global,
        state_root,
        chat_dir,
        phase::own_release_root(),
        Some(map_tasks),
    );
    startlog::stage("duty 6 hooks");
    use fleetd_bones::stack_pass::{hub::HookCalls, look};
    let ring = Arc::clone(&hooks);
    let hook: HookCalls = Arc::new(move || {
        let (age, calls) = ring.recent_calls();
        (age, calls.into_iter().map(|(at, wall, _cpu)| (at, wall)).collect())
    });
    let live_resident = phase::is_live_resident(&fleet_setting.text_or_shipped("release.follow.front_unit"));
    let writer = live_resident.then(look::systemctl);
    let tail_hooks = Arc::clone(&hooks);
    let door_hooks = Arc::clone(&hooks);
    let skills_setting = fleet_setting.clone();
    let skills_global = global.to_path_buf();
    let skills_fab_global = fab_home.join("_global");
    let skills_release = phase::own_release_root();
    let skills_read: fleetd_bones::stack_pass::hub::SkillsRead = Arc::new(move || {
        let culture = skills_setting
            .text("fleet.culture")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "plain".to_owned());
        let hub_res = fleetd_housekeeping::doctor::read_skills_hub(Some(&skills_fab_global));
        fleetd_bones::stack_pass::hub::sample_skills_health(
            &culture,
            &skills_global,
            Some("cultures"),
            skills_release.as_deref(),
            hub_res,
        )
    });
    let discard_probe: Option<fleetd_bones::stack_pass::hub::DiscardProbe> = live_resident
        .then(|| Arc::new(fleetd_bones::stack_pass::hub::fstrim_status) as fleetd_bones::stack_pass::hub::DiscardProbe);
    let guards_global = global.to_path_buf();
    let front = held.then(|| look::FrontRead {
        root: state_root.to_path_buf(),
        deadline_folder: Some(recorder::Paths::for_front(global, state_root).folder),
        listeners: None,
        global_dir: Some(global.to_path_buf()),
        release_root: phase::own_release_root(),
        store_opening: opening_slot.map(|slot| Arc::new(move || slot.get().copied()) as look::StoreOpeningRead),
        hook_tail: Some(Arc::new(move || {
            fleetd_bones::stack_pass::native_from_tail_summary(&tail_hooks.tail_summary())
        }) as look::HookTailRead),
        phone_door: web_slots.as_ref().map(|s| {
            let slot = Arc::clone(&s.phone_door);
            Arc::new(move || slot.lock().ok().and_then(|g| g.clone())) as fleetd_bones::stack_pass::hub::PhoneDoorRead
        }),
        console_pages: web_slots.as_ref().map(|s| {
            let slot = Arc::clone(&s.console_pages);
            Arc::new(move || slot.get().and_then(|f| f())) as fleetd_bones::stack_pass::hub::ConsolePagesRead
        }),
        discard_probe,
        skills_read: Some(skills_read),
        dead_triggers: live_resident.then(look::live_dead_triggers),
        door_notes: live_resident
            .then(|| Arc::new(move || door_hooks.door_notes()) as fleetd_bones::stack_pass::hub::DoorNotesRead),
        guard_facts_over: Some(Arc::new(move || {
            let keeper = || fleetd_seats::realms::keeper_of(&guards_global, None, &["rust/crates/fleetd-hooks/src/hubcost"]);
            fleetd_hooks::facts::over_cap()
                .into_iter()
                .map(|o| fleetd_bones::stack_pass::hub::GuardFactOver {
                    fact: o.fact,
                    times: o.times,
                    last_bytes: o.last_bytes,
                    cap: o.cap,
                    last_at: o.last_at,
                    keeper: keeper(),
                })
                .collect()
        })),
        ..look::FrontRead::default()
    });
    let seat_of = seat_births_resolver(Arc::clone(&seats), global, state_root, chat_dir);
    let helper_line: look::HelperLine = {
        let store = fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global);
        Arc::new(move |seat: &str, helper: &str, key: &str, line: Option<&str>| {
            fleetd_chat::boundary::helper_line(&store, seat, helper, key, line)
        })
    };
    let hub = look::mount_seat(
        &bones,
        look::Roots::live(),
        writer.clone(),
        Some(hook),
        Some(fleetd_bones::stack_pass::hub::clock_cost(bones.job_costs())),
        Some(seat_of),
        None,
        front,
        Some(fleetd_hooks::hubcost::trap_root(global)),
        Some(helper_line),
    )
    .map_err(|e| format!("duty 5 stack look: {e}"))?;
    if let Some(slots) = web_slots.as_ref() {
        let _ = slots.stack_hub.set(Arc::clone(&hub));
    }
    let _ = stack_cell.set(Arc::clone(&hub));
    fleetd_hooks::mount_beat_passes(&bones, global).map_err(|e| format!("duty 6 beat passes: {e}"))?;
    // Duty 13's resident incident watch mounted after `hub` so it binds live `stack_pass` vitals,
    // the landing systems, planner quota headroom, hook homes, seat leads, handover state, and repairs.
    let incidents_resume = residentpasses::mount_incidents_pass(
        &bones,
        &pass_roots,
        Arc::clone(&housekeeping),
        fleet_setting.clone(),
        flips_handle,
        web_slots.clone(),
        Some(Arc::clone(&stands)),
        Some(Arc::clone(&hub)),
        Arc::clone(&tasks),
    )?;
    let _ = resume_slot.set(incidents_resume);
    if held && phase::own_release_root().is_some() {
        let page = landtell::readiness_page(chat_dir, state_root, Arc::clone(&seats));
        fleetd_bones::stack_pass::layers::readiness::mount(&bones, &hub, page)?;
        fleetd_bones::stack_pass::layers::mount(
            &bones,
            &hub,
            stack_layer_sources(
                global,
                state_root,
                &fleet_setting,
                &seats,
                &planner,
                &tasks,
                &chat,
                &census_reads,
                promise_sample,
            ),
            { let seats = Arc::clone(&seats); move || seats.stack_seats() },
        )
        .map_err(|e| format!("duty 5 stack layers: {e}"))?;
    } else {
        bones.note_test_front_gated(&[fleetd_bones::stack_pass::layers::LOOK, fleetd_bones::stack_pass::layers::readiness::SUB]);
    }
    if phase::own_release_root().is_some() {
        let kill = Some(fleetd_bones::stack_pass::births::live_kill());
        let mains_seats = Arc::clone(&seats);
        let mains: fleetd_bones::stack_pass::births::Mains =
            Arc::new(move |seat: &str| seat_main_pids(&mains_seats.walk_census(), seat));
        let look_mains_seats = Arc::clone(&seats);
        let look_mains: fleetd_bones::stack_pass::births::Mains =
            Arc::new(move |seat: &str| seat_main_pids(&look_mains_seats.walk_census_cached(), seat));
        look::bind_seat_mains(&hub, look_mains);
        look::bind_land_routes(&hub, land_routes(&tasks));
        // Who hears of a births ask the seat does not answer: its project's lead, then the paging order's next names.
        let (lead_seats, lead_setting) = (Arc::clone(&seats), fleet_setting.clone());
        let leads: fleetd_bones::stack_pass::births::Leads = Arc::new(move |seat: &str| {
            let record = lead_seats.seat_record(seat).ok().flatten().unwrap_or_default();
            lead_seats.lead_candidates(&record, &|key| lead_setting.found(key))
        });
        fleetd_bones::stack_pass::wake::mount_bar(
            &bones,
            landtell::bones(chat_dir, state_root),
            &hub,
            std::path::Path::new("/proc"),
            std::process::id(),
            fleetd_bones::stack_pass::births::SeatBar { kill, mains: Some(mains), leads: Some(leads) },
        )
        .map_err(|e| format!("duty 5 stack wake: {e}"))?;
        let live = bones.live();
        let keeper = escalation(global);
        let lead: fleetd_bones::sensors::Lead = Arc::new(move || Some(live.now().text("incidents.lead_seat")).filter(|s| !s.is_empty()).or_else(|| keeper()));
        let (rows, checks) = fleetd_bones::sensors::from_stack(&hub, &bones.live(), global);
        fleetd_bones::sensors::mount_led(&bones, rows, checks, landtell::bones(chat_dir, state_root), lead)
            .map_err(|e| format!("duty 5 sensors: {e}"))?;
    } else {
        bones.note_test_front_gated(&[
            fleetd_bones::stack_pass::wake::SUB,
            fleetd_bones::sensors::TICK,
            fleetd_bones::sensors::LOOK,
            fleetd_bones::sensors::DISAGREE_SUB,
        ]);
    }
    if phase::own_release_root().is_some() {
        fleetd_bones::pressure::mount(&bones, look::Roots::live()).map_err(|e| format!("duty 5 pressure: {e}"))?;
        fleetd_bones::desktop_wake::mount(&bones, look::Roots::live(), None)
            .map_err(|e| format!("duty 5 desktop-wake: {e}"))?;
    } else {
        bones.note_test_front_gated(&[
            fleetd_bones::pressure::CORES_TICK,
            fleetd_bones::pressure::MEMORY_TICK,
            fleetd_bones::desktop_wake::TICK,
        ]);
    }
    if phase::own_release_root().is_some() {
        let stats = Arc::clone(&hooks);
        fleetd_bones::afterloss::mount(&bones, Arc::new(move || stats.stats()), landtell::bones(chat_dir, state_root))
            .map_err(|e| format!("duty 5 after-only loss: {e}"))?;
    } else {
        bones.note_test_front_gated(&[fleetd_bones::afterloss::TICK]);
    }
    let reflex = Arc::new(reflex_duty(global, Arc::clone(&settings_duty)));
    let precompute = Arc::new(precompute::PrecomputeDuty::new(
        precompute::refresher_with_homes(
            global,
            chat_dir,
            state_root,
            Arc::clone(&seats),
            Arc::clone(&settings_duty),
            shared_precompute_homes,
        ),
        phase::own_release_root().is_some(),
    ));
    let score_tasks = Arc::clone(&tasks);
    let score_tasks_global = global.to_path_buf();
    let score_meter_global = global.to_path_buf();
    let score_settings = Arc::clone(&settings_duty);
    let score_shipped_fab = std::sync::OnceLock::new();
    let score = Arc::new(
        // One board: the hourly pass (tick::scoreboard, --state-root <global>) and `fab score` publish to the same file, the global
        // dir's; the front's own state root holds none.
        fleetd_actuators::Score::new(global, global)
            .with_own_root(fleetd_gates::escalation::measured_repo(
                global.parent().unwrap_or(global),
                crate::phase::own_release_root().as_deref(),
            ))
            .with_tasks(Arc::new(move || tick::score_rows(&score_tasks, &score_tasks_global)))
            .with_verdicts(Arc::new(move || tick::main_verdicts(&score_meter_global)))
            .with_setting(Arc::new(move |key: &str| {
                if let Some(fab) = score_settings.fold().get("fab") {
                    fab.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
                } else {
                    score_shipped_fab
                        .get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fab)
                        .default_of(key)
                        .map(fleetd_store::settings::val::to_serde)
                }
            })),
    );
    let digest_tasks = Arc::clone(&tasks);
    let digest = Arc::new(
        fleetd_actuators::Digest::new(global, state_root)
            .with_custody(Arc::new(move |limit| digest_tasks.custody_digest(limit)))
            .with_recovery(recovery_reader),
    );
    let undo = Arc::new(undo::Undo::new(global, state_root, Arc::clone(&tasks)));
    let release = Arc::new(fleetd_release::ReleaseDuty::new(global).with_export_check(tick::export_check).with_follower(break_glass::words));
    let modules_tools = Arc::new(modules_tools::ModulesToolsDuty::new(phase::own_release_root()));
    // The release print (fleetd-actuators resident.rs `report_unmounted`): a job whose setting says run and whose
    // body is not mounted says so in the start log, instead of staying dark. It reads only, so a held front hears it. Last
    // in the composition: read before the later duties mounted, it named their jobs unmounted at every start.
    fleetd_actuators::resident::report_unmounted(&bones, install_kind(global));
    let console = Arc::new(fleetd_console::ConsoleDuty::new(global, state_root, chat_dir));
    console.open_signs();
    Ok((vec![
        precompute,
        undo,
        modules_tools,
        bones,
        hooks,
        release,
        planner,
        tasks,
        signed_chat,
        store,
        Arc::new(fleetd_store::EventsDuty::new(state_root)),
        Arc::new(fleetd_store::ReplicaDuty::new(global)),
        Arc::new(togglecli::Switches(Arc::clone(&settings_duty))),
        settings_duty,
        Arc::new(map),
        housekeeping,
        seats,
        console,
        reflex,
        Arc::new(fleetd_actuators::SecretsNotify::new(global, state_root)),
        Arc::new(fleetd_actuators::Elder::new(global)),
        score,
        digest,
        land,
        eval,
        Arc::new(notary::NotaryDuty::new(global, state_root)),
    ], hub))
}

fn seed_task_text(row: &fleetd_tasks::record::Row) -> String {
    let when = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_f64).map(fleetd_infra::time::epoch_ts_f64).unwrap_or_default();
    let field = |key: &str, default: &str| {
        row.get(key).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).unwrap_or(default).to_owned()
    };
    let mut parts = vec![
        format!("Title: {}", field("title", "(untitled)")),
        format!(
            "Status: {} | Priority: {} | Owner: {} | Project: {}",
            field("state", "unknown"),
            field("priority", "-"),
            field("owner", "-"),
            field("project", "-"),
        ),
    ];
    for (key, label) in [("next", "Next"), ("criteria", "Done when"), ("refs", "Refs"), ("closed_reason", "Closed reason")] {
        let words: Vec<&str> = match row.get(key) {
            Some(serde_json::Value::Array(all)) => all.iter().filter_map(serde_json::Value::as_str).collect(),
            one => one.and_then(serde_json::Value::as_str).into_iter().collect(),
        };
        parts.extend(words.iter().filter(|s| !s.trim().is_empty()).map(|s| format!("{label}: {}", s.trim())));
    }
    let comments: Vec<String> = row.get("comments").and_then(serde_json::Value::as_array).into_iter().flatten().filter_map(|c| {
        let c = c.as_object()?;
        let text = c.get("text").or_else(|| c.get("body")).and_then(serde_json::Value::as_str)?.trim().to_owned();
        if text.is_empty() { return None; }
        let who = c.get("from").or_else(|| c.get("by")).or_else(|| c.get("author")).and_then(serde_json::Value::as_str).unwrap_or("unknown");
        Some(format!("  - [{who} @ {}] {text}", when(c.get("at"))))
    }).collect();
    if !comments.is_empty() {
        parts.push("Comments:".to_owned());
        parts.extend(comments);
    }
    parts.join("\n")
}

/// What a build reads of a row beside its text: its names, where it stands, who worked on it (once for each comment) and since when.
fn seed_task_value(row: &fleetd_tasks::record::Row) -> serde_json::Value {
    let by: Vec<&serde_json::Value> = row.get("owner").into_iter()
        .chain(row.get("comments").and_then(serde_json::Value::as_array).into_iter().flatten().filter_map(|c| c.get("by"))).collect();
    serde_json::json!({"id": row.get("id"), "title": row.get("title"), "status": row.get("state"), "next": row.get("next"), "by": by, "since": row.get("created")})
}

/// The seat's open rows, duty 8's [`fleetd_tasks::Tasks::open_rows_of`].
fn seed_open_rows_reader(tasks: std::sync::Weak<fleetd_tasks::Tasks>) -> fleetd_seats::duty::OpenRowsFn {
    Arc::new(move |seat: &str| tasks.upgrade().ok_or("the tasks duty is not composed")?.open_rows_of(seat))
}

fn seed_task_reader(tasks: std::sync::Weak<fleetd_tasks::Tasks>) -> fleetd_seats::experts::SeedTaskReader {
    Arc::new(move |ids: &[String]| {
        let Some(tasks) = tasks.upgrade() else {
            return ids.iter().map(|id| Err(format!("task {id}: the task fold is not composed yet, so nothing was read"))).collect();
        };
        ids.iter().map(|token| {
            let Some(norm) = fleetd_tasks::record::row_id(token) else {
                return Err(format!("task {token}: not a task id fleet can name (want task/<id>, <project>/<id>, #<id>, or <id>)"));
            };
            let bare = norm.strip_prefix("task/").unwrap_or(&norm);
            let mut found = tasks.row(&norm);
            if matches!(found, Ok(None)) && bare != norm {
                found = tasks.row(bare);
            }
            match found {
                Ok(Some(row)) => Ok(fleetd_seats::experts::SeedTask {
                    value: seed_task_value(&row),
                    text: seed_task_text(&row),
                }),
                Ok(None) => Err(format!("task {token}: task not found")),
                Err(why) => Err(format!("task {token}: {why}")),
            }
        }).collect()
    })
}

fn reflex_duty(global: &Path, settings_duty: Arc<fleetd_store::SettingsDuty>) -> fleetd_actuators::Reflex {
    let shipped_fleet = std::sync::OnceLock::new();
    fleetd_actuators::Reflex::new(global).with_setting(Arc::new(move |key: &str| {
        if let Some(fleet) = settings_duty.fold().get("fleet") {
            fleet.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        } else {
            shipped_fleet
                .get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fleet)
                .default_of(key)
                .map(fleetd_store::settings::val::to_serde)
        }
    }))
}

/// Duty 2 over this front's roots, with `seat rename`'s cross-duty seams bound at the point the seam docstring names:
/// after the composition knows the chat store this front serves (the front owns both crates, so no cycle blocks it).
/// The chat store and identity store the rename moves are the ones duty 9 and this register already read.
fn seats_duty(global: &Path, state_root: &Path, chat_dir: &Path) -> fleetd_seats::SeatsDuty {
    let (proxy_global, plan_global) = (global.to_path_buf(), global.to_path_buf());
    let rules_root = state_root.to_path_buf();
    let scope_admin = state_root.join(keys::ADMIN_KEY_FILE);
    fleetd_seats::SeatsDuty::new(global, state_root, Some(chat_dir.to_path_buf()))
        .with_scope_admin(Arc::new(move || keys::public_key(&scope_admin)))
        .with_proxy_ensure(Arc::new(move |record| fleetd_store::proxyconfig::ensure(record, &proxy_global)))
        .with_proxy_plan(Arc::new(move |record, then| fleetd_store::proxyconfig::plan(record, &plan_global, then)))
        // Whether the API key of a project's own account reads, before a start of one of its agents.
        .with_secret_reads({
            let (global, state_root) = (global.to_path_buf(), state_root.to_path_buf());
            Arc::new(move |reference| fleetd_actuators::secrets_cli::account_key_reads(&global, &state_root, reference))
        })
        .with_grants_card(Arc::new(move |global: &Path, settings: &std::collections::BTreeMap<String, serde_json::Value>, seat: &str| {
            // His grants, then his standing rules: first turns and fold seeds carry the head a compaction does.
            fleetd_hooks::powercompact::standing_head(global, Some(&rules_root), settings, Some(seat))
        }))
        .with_settled_refresh({
            let rules_root = state_root.to_path_buf();
            Arc::new(move |global: &Path, settings: &std::collections::BTreeMap<String, serde_json::Value>, seat: &str, session: Option<&str>| {
                fleetd_hooks::powercompact::refresh_head_for_seat(Some(&rules_root), global, settings, seat, session);
            })
        })
        // The wall door's own page door: ending its rest early takes its notice back from the seat that read it.
        .with_seat_tell(landtell::bones(chat_dir, state_root))
        .with_room_post(landtell::bones_room(chat_dir, state_root))
        .with_learn({
            let global = global.to_path_buf();
            Arc::new(move |caps, args| fleetd_actuators::slice::seat_learn(&global, caps, args))
        })
        .with_toggle({
            let global = global.to_path_buf();
            Arc::new(move |caps, who, args| crate::togglecli::seat_toggle(&global, caps, who, args))
        })
        // `seat window`'s one write, through the same writer and for the same reason.
        .with_seat_word({
            let global = global.to_path_buf();
            Arc::new(move |who, key, because, edit| {
                use fleetd_store::settings::{catalog::Catalog, products::Product};
                let product = Product::fleet(&global, None, Catalog::shipped_fleet_arc());
                product.rewrite_words(key, who, because, &mut |held| Ok(edit(held))).map(|_| ())
            })
        })
        .with_default_grants(default_grants(global))
        .with_dots(seat_dots(global, state_root, chat_dir))
        // The seat facts (turn, answered, line) read duty 11's settings fold by key, as the console's seat walk does:
        // unbound, every key the host override does not carry read unread and the line stayed Unknown.
        .with_fact_settings(Arc::new(server::FleetSettings::new(global, state_root)))
        // Every fold runs in `fleetd fold-child` under its child memory bound, never in this process.
        .with_fold_runner(fleetd_seats::foldjob::child_runner(None))
        .with_capacity_fold(capacity_fold(global))
        .with_proxy_units(Arc::new(fleetd_seats::proxy::SystemUnits::default()))
        .with_program_path(std::env::var_os("PATH"))
        .with_panequota_run(Arc::new(fleetd_seats::panequota::systemctl))
        .with_background_census(fleetd_planner::census::background_censuses(global))
        .with_live_subagents(fleetd_planner::census::rest_reader(global))
        .with_devin_subagents(fleetd_planner::census::devin_reader())
        .with_helper_census(fleetd_planner::census::helper_census(global))
        .with_helper_lines(helper_lines(global))
        .with_drop_poster({
            let (global, state_root, chat_dir) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
            Arc::new(move |row: &serde_json::Map<String, serde_json::Value>| {
                let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
                let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
                let product = fleetd_store::settings::products::Product::fleet(&global, None, fleetd_store::settings::catalog::Catalog::shipped_fleet_arc());
                let setting = |key: &str| product.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
                let room = "alerts".to_owned();
                let lead = fleetd_seats::realms::keeper_of(&global, None, &[crate::landtell::SILENT_DROP, "rust/crates/fleetd-seats/src/duty/silentdrop.rs"])
                    .or_else(|| setting("seats.integrator_seat").and_then(|v| v.as_str().map(str::to_owned))).unwrap_or_default();
                let seat = row.get("seat").and_then(|v| v.as_str()).unwrap_or("");
                let mut names: Vec<String> = Vec::new();
                for n in [seat, lead.as_str()] { if !n.is_empty() && !names.iter().any(|x| x == n) { names.push(format!("@{n}")); } }
                let mentions = names.join(" ");
                let family = row.get("family").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("this seat's model");
                let tokens = match row.get("output_tokens") { Some(serde_json::Value::Null) | None => "None".to_owned(), Some(v) => v.to_string() };
                let ts = row.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                let session = row.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let text = format!("{mentions} SILENT-DROP detected on {seat}: {family} produced {tokens} output_tokens but the completion arrived EMPTY (proxy drop-after-generate, not a refusal). transcript {session} at {ts}. [silent-drop watchdog]");
                let key = serde_json::to_string(&[seat, session, ts]).unwrap_or_default();
                fleetd_chat::post::machine_row(&store, &room, crate::landtell::SILENT_DROP, &text, seed.as_ref(), Some(&key))
                    .map(|_| true).map_err(|e| e.to_string())
            })
        })
}

fn helper_lines(global: &Path) -> fleetd_seats::atrest::HelperLines {
    let global = global.to_path_buf();
    Arc::new(move |record: &serde_json::Map<String, serde_json::Value>, pids: &[i32], proc_root: &Path| {
        fleetd_planner::census::helpers_of(&global, record, pids, proc_root)
    })
}

/// Every seat's dots as the Agents page draws them, read by the console's own whole read (`read_seats_unified`)
/// over the console's own walk and roster sources, for the pass that keeps them green (`fleetd_seats::seatdots`).
/// When the served console starts (`server.rs`), `bind_dots` supersedes this fallback with `Console::seat_dots`
/// so the watcher shares the console's `seat_health` reader and warm-start cache.
fn seat_dots(global: &Path, state_root: &Path, chat_dir: &Path) -> fleetd_seats::seatdots::DotsFn {
    seat_dots_with_health(global, state_root, chat_dir, None)
}

pub(crate) fn seat_dots_with_health(
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    seat_health: Option<fleetd_console::seat_walk::SeatHealthReader>,
) -> fleetd_seats::seatdots::DotsFn {
    let (global, state_root, chat_dir) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
    Arc::new(move || {
        let settings: Arc<dyn fleetd_seats::host::Settings + Send + Sync> =
            Arc::new(server::FleetSettings::new(&global, &state_root));
        let walk = fleetd_console::seat_walk::LiveWalk {
            global_dir: global.clone(),
            state_root: state_root.clone(),
            settings: Arc::clone(&settings),
            chat_dir: chat_dir.clone(),
            proc_root: std::path::PathBuf::from("/proc"),
        };
        let roster_sources = fleetd_console::seat_walk::RosterSources {
            global_dir: global.clone(),
            chat_dir: chat_dir.clone(),
            settings,
            seat_health: seat_health.clone(),
        };
        let limits = fleetd_console::ReadLimits::from_settings(&fleetd_console::ConsoleSettings::default());
        let store = fleetd_console::BackingStore::new(state_root.as_path(), limits).with_global_root(global.as_path());
        fleetd_console::seat_card::dots_of(&fleetd_console::read_seats_unified(
            &store,
            Some(&walk),
            None,
            Some(&roster_sources),
        ))
    })
}

fn seed_row_reader(chat_dir: &std::path::Path, state_root: &std::path::Path, global: &std::path::Path) -> fleetd_seats::experts::SeedRowReader {
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    Arc::new(move |ids: &[String]| {
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        fleetd_chat::locate::locate_and_read_rows(&store, ids, "expert build --rows")
            .into_iter()
            .map(|found| {
                let (id, room, row) = found?;
                Ok(fleetd_seats::experts::SeedRow {
                    value: serde_json::json!({"id": id, "room": room, "from": fleetd_chat::render::field(&row, "from", "unknown"),
                        "ts": fleetd_chat::render::field(&row, "ts", ""), "text": fleetd_chat::render::field(&row, "text", "")}),
                    text: fleetd_chat::render::field(&row, "text", ""),
                })
            })
            .collect()
    })
}

pub(crate) fn capacity_fold(global: &Path) -> fleetd_seats::CapacityFoldFn {
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    let product = Product::fleet(global, None, Catalog::shipped_fleet_arc());
    Arc::new(move || {
        let words = |key: &str| product.lookup(key, None).map(|(value, _)| val::to_serde(&value));
        let families = words("capacity.provider_families")
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_owned).collect()))
            .unwrap_or_default();
        let native = words("seats.native_family").and_then(|v| v.as_str().map(str::to_owned));
        (families, native)
    })
}

fn forgotten_project(projection: &std::path::Path, authored: &std::path::Path, project: &str) -> Result<bool, String> {
    let reg = fleetd_store::registry_read::read_layer(projection).map_err(|e| e.0.to_string())?;
    let auth = fleetd_store::registry_read::read_layer(authored).map_err(|e| e.0.to_string())?;
    let merged = fleetd_store::registry_read::merge(&reg, &auth)?;
    let lists = |doc: &fleetd_infra::pyjson::PyJson, key: &str| -> bool {
        doc.get(key).and_then(|v| match v { fleetd_infra::pyjson::PyJson::Object(entries) => Some(entries), _ => None })
            .is_some_and(|entries| entries.iter().any(|(name, _)| name == project))
    };
    if lists(&merged, "projects") {
        return Ok(false);
    }
    Ok(lists(&auth, "forgotten_projects"))
}

#[cfg(test)]
mod relaunch_census {
    use serde_json::json;
    use std::fs;

    #[test]
    fn the_front_binds_the_censuses_so_a_folded_seat_relaunches_unless_its_work_lives() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("current-relaunch-census-{pid}"));
        let _ = fs::remove_dir_all(&root);
        let (global, home) = (root.join("_global"), root.join("home"));
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(state_root.join("seats")).unwrap();
        let own = format!("11111111-2222-4333-8444-{:012x}", pid);
        let folder = home.join("projects/-w-p");
        let subs = folder.join(&own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        // The live harness holding the fold: this process, proved by the registry's procStart against /proc.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let ticks = stat[stat.rfind(')').unwrap() + 2..].split_whitespace().nth(19).unwrap().to_owned();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64;
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(home.join(format!("sessions/{pid}.json")),
                  json!({"pid": pid, "sessionId": own, "startedAt": now_ms - 60_000.0, "procStart": ticks}).to_string()).unwrap();
        let line = |v: serde_json::Value| format!("{v}\n");
        let launch = line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_a1", "name": "Agent", "input": {"description": "copied lane"}}]}}))
            + &line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_a1", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "a1"}}));
        // A copied result that proves nothing launched or not: the prefix lost its evidence, so only a clean census settles it.
        let lost = line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_x", "content": "ok"}]}, "toolUseResult": null}));
        let agent = |reason: &str| {
            let content = if reason == "end_turn" { json!({"type": "text", "text": "done"}) } else { json!({"type": "tool_use"}) };
            fs::write(subs.join("agent-a1.jsonl"), line(json!({"type": "assistant", "message": {"stop_reason": reason, "content": [content]}}))).unwrap();
        };
        let fold = |text: &str| {
            fs::write(folder.join(format!("{own}.jsonl")), text).unwrap();
            fs::write(folder.join(format!("{own}.rewind.json")), json!({"format": "cv-rewind", "lines_written": text.matches('\n').count()}).to_string()).unwrap();
        };
        let duty = super::seats_duty(&global, &state_root, &state_root.join("chat"));
        let rec = json!({"config_home": home.display().to_string(), "session": own});
        let rec = rec.as_object().unwrap();

        fold(&(launch.clone() + &lost));
        agent("end_turn");
        let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None, false);
        assert_eq!(got, Ok(()), "a dead copied agent and a clean census of the fold's harness relaunch");

        fold(&launch);
        agent("tool_use");
        let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None, false);
        assert!(got.as_ref().is_err_and(|e| e.contains("live background work") && e.contains("copied lane")), "{got:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: seed_row_reader resolving 40 rows from a 1.3 MiB room must not re-read the whole room per row
    #[test]
    fn slice99_seed_row_reader_reads_room_without_quadratic_rescan() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("seed-row-reader-s99-{pid}"));
        let _ = fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
        let chat_dir = state_root.join("chat");
        fs::create_dir_all(&chat_dir).unwrap();
        let pad = "x".repeat(12_000);
        let mut raw = String::with_capacity(1_500_000);
        let mut ids = Vec::new();
        for i in 0..110u32 {
            let id = format!("{:012x}", 0x1000_0000_0000u64 + u64::from(i));
            if i < 40 {
                ids.push(id.clone());
            }
            raw.push_str(&json!({"id": id, "from": "lead", "ts": "2026-12-25T12:00:00Z", "text": format!("row-{i} {pad}")}).to_string());
            raw.push('\n');
        }
        fs::write(chat_dir.join("culture.jsonl"), &raw).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let reader = super::seed_row_reader(&chat_dir, &state_root, &global);
        // Warm once to populate room/span index on disk.
        let first = reader(&ids[..1]);
        assert!(first[0].is_ok(), "{:?}", first[0].as_ref().err());
        let mark = fleetd_infra::proc::thread_read_mark();
        let got = reader(&ids);
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert_eq!(got.len(), 40);
        assert!(got.iter().all(Result::is_ok), "all 40 rows must resolve");
        assert!(delta < raw.len() as u64, "40 indexed seed rows (~480 KiB payload) must not re-read the {} B room whole, read {delta} B", raw.len());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_that_stands_again_is_live_whatever_its_tombstone_says() {
        let root = std::env::temp_dir().join(format!("forgotten-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (projection, authored) = (root.join("registry.json"), root.join("registry-authored.json"));
        fs::create_dir_all(&root).unwrap();
        let tombstone = |path: &str| json!({"record": {"name": "shop", "path": path}});
        let write = |path: &std::path::Path, v: serde_json::Value| fs::write(path, v.to_string()).unwrap();
        // Forgotten and gone: the note stands. The projection keeps its row on purpose after a gone-folder forget
        // (registry_write.rs:877-879); the merge removes it at the tombstone's path, so the name stays forgotten.
        write(&authored, json!({"projects": {}, "forgotten_projects": {"shop": tombstone("/gone/shop")}}));
        write(&projection, json!({"projects": {"shop": {"name": "shop", "path": "/gone/shop"}}}));
        assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(true), "a forgotten project's drop is a note");
        // Forgotten at another folder and standing again: the tombstone stays, the project is live.
        write(&authored, json!({"projects": {"shop": {"name": "shop", "path": "/here/shop"}}, "forgotten_projects": {"shop": tombstone("/gone/shop")}}));
        write(&projection, json!({"projects": {"shop": {"name": "shop", "path": "/here/shop"}}}));
        assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(false), "a standing project's drop fails");
        // Unknown to both: not forgotten, the drop fails as before.
        write(&authored, json!({"projects": {}, "forgotten_projects": {}}));
        write(&projection, json!({"projects": {}}));
        assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(false), "an unknown project's drop fails");
        let gone = root.join("gone-shop");
        let rec = json!({"name": "shop", "path": gone.display().to_string()});
        write(&projection, json!({"projects": {"shop": rec}}));
        write(&authored, json!({"projects": {"shop": rec}}));
        fleetd_store::registry_write::forget(&projection, &authored, "shop", true, std::time::Duration::from_secs(5))
            .expect("a gone-folder forget archives");
        let pop = fleetd_tasks::lanes::projects(&root).expect("the population reads");
        let st = fleetd_tasks::settings::Settings::load(&root).expect("the settings read");
        let why = fleetd_tasks::lanes::lead_of(&root, "shop", &pop, &st.lanes).expect_err("a forgotten project's lead does not resolve");
        assert!(why.contains("has no authored team"), "the real lead_of's refusal on a gone-folder forget: {why}");
        assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(true), "the note read answers the registry, not the words");
        assert!(super::forgotten_project(&root.join("gone.json"), &root.join("gone-too.json"), "shop").is_ok(), "a missing layer reads as empty");
        write(&projection, json!({"projects": []}));
        assert!(super::forgotten_project(&projection, &authored, "shop").is_err(), "a malformed population fails the drop");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod seat_fact_settings {
    use fleetd_seats::census::{Census, Kind, Row};
    use serde_json::json;

    /// The front binds duty 11's fold: with no settings.json at all, a seat its hooks saw answer is judged.
    #[test]
    fn the_seats_duty_reads_the_shipped_catalog_for_its_seat_facts() {
        let root = std::env::temp_dir().join(format!("current-seat-fact-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let rs = global.join(".state").join("reflex-state").join("sess-s1");
        std::fs::create_dir_all(&rs).unwrap();
        std::fs::write(rs.join("counters.json"), json!({"call-at": now - 30.0, "turn-opened-at": now - 35.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut record = json!({"v": 2, "seat": "s1", "harness": "claude-native", "session": "sess-s1"}).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "s1", &mut record).unwrap();
        let mut census = Census::default();
        census.rows.push(Row {
            pid: 4242, ppid: 1, starttime: 100, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("s1".into()), home: None, session: Some("sess-s1".into()), session_via: None, attribution: "env", family_env: None, session_shared: false,
            harness_pid: None, cwd: None, pane: None, leader: None, parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert("s1".into(), vec![4242]);
        let duty = super::seats_duty(&global, &state_root, &chat_dir);
        let (v, facts) = duty.verdict_with("s1", &census, &root.join("proc")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_ne!(v.state, fleetd_seats::state::UNKNOWN, "the shipped catalog answers the facts' keys: {v:?} {:?}", facts.details);
        assert_eq!(facts.answered, fleetd_seats::Fact::Bool(true), "{:?}", facts.details);
    }

    #[test]
    fn the_seats_duty_reads_the_agents_pages_own_list_of_signs() {
        let root = std::env::temp_dir().join(format!("front-seat-dots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::write(state_root.join("seats/s1.json"),
            json!({"seat": "s1", "harness": "claude-native", "project": "p", "config_home": root.join("no-home")}).to_string()).unwrap();
        let read = super::seats_duty(&global, &state_root, &state_root.join("chat")).dots_reader().expect("the front binds the dots");
        let rows = read();
        let _ = std::fs::remove_dir_all(&root);
        let rows = rows.unwrap();
        assert_eq!(rows.iter().map(|r| r.seat.as_str()).collect::<Vec<_>>(), ["s1"]);
        assert!(rows[0].dots.is_empty(), "{:?}", rows[0]);
    }

    #[test]
    fn the_dots_watcher_matches_the_agents_page_key_by_key_for_a_dead_inbox_watch() {
        use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::process::{Child, Command, Stdio};
        use std::sync::Arc;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        struct NoRoster;
        impl Roster for NoRoster { fn known(&self, _: &str) -> Option<bool> { Some(false) } }
        struct Reap(Child);
        impl Drop for Reap { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }

        let root = std::env::temp_dir().join(format!("front-seat-dots-15187-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, home, wt) = (root.join(".fleet/_global"), root.join("toy-home"), root.join("wt"));
        let (state_root, chat_dir) = (global.join("fleetd-front"), global.join("fleetd-front/chat"));
        for dir in [&state_root, &chat_dir, &state_root.join("seats"), &home, &wt, &global.join(".state")] {
            std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir).unwrap();
        }
        std::fs::write(global.join("settings.json"), json!({
            "console.enabled": true, "console.port": 0, "owner_web.port": 0,
            "console.warm_on_start": true, "console.seats_ttl_s": 30.0
        }).to_string()).unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let rs = global.join(".state/reflex-state/sess-toy");
        std::fs::create_dir_all(&rs).unwrap();
        std::fs::write(rs.join("counters.json"), json!({"call-at": now - 5.0, "turn-opened-at": now - 10.0}).to_string()).unwrap();
        std::fs::create_dir_all(global.join("skills-hub/demo")).unwrap();
        std::fs::write(global.join("skills-hub/demo/SKILL.md"), "# Demo\n").unwrap();
        std::fs::write(home.join("CLAUDE.md"), "# Rules\n").unwrap();
        std::fs::write(home.join(".credentials.json"), "{}").unwrap();
        std::os::unix::fs::symlink(global.join("skills-hub"), home.join("skills")).unwrap();
        let hooks = fleetd_seats::seathooks::HookRows::of_estate(&global).written("claude-settings", &serde_json::Map::new()).unwrap().unwrap();
        std::fs::write(home.join("settings.json"), serde_json::Value::Object(hooks).to_string()).unwrap();
        std::fs::write(global.join(".state/faces.json"), json!({"toy": "(o.o)"}).to_string()).unwrap();
        std::fs::write(state_root.join("seats/toy.json"), json!({
            "v": 2, "seat": "toy", "harness": "claude-native", "family": "claude", "project": "toy-proj",
            "config_home": home, "cred_home": home, "worktree": wt, "session": "sess-toy", "started_at": now - 600.0
        }).to_string()).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), json!({
            "toy": {"room": "ops", "family": "claude", "attendance": {"state": "DEAF", "why": "no live inbox watch", "at": now}}
        }).to_string()).unwrap();

        let claude = root.join("claude");
        std::fs::write(&claude, "#!/bin/sh\necho up\nread -r _\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = Command::new(&claude)
            .env_clear().env("HOME", &root).env("FLEET_HOME", root.join(".fleet"))
            .env("FLEET_CHAT_NAME", "toy").env("FLEET_HEADLESS_HANDLE", "toy-pane").env("CLAUDE_CONFIG_DIR", &home)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut up = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut up).unwrap();
        let _reap = Reap(child);

        let seats = Arc::new(super::seats_duty(&global, &state_root, &chat_dir));
        let bones = Arc::new(fleetd_bones::Bones::compose(&global).expect("bones"));
        fleetd_seats::healthtick::mount(&bones, Arc::clone(&seats), fleetd_seats::healthtick::Bindings::default()).unwrap();
        let front = crate::server::start(&state_root, &global, vec![Arc::clone(&seats) as Arc<dyn Duty>, bones as Arc<dyn Duty>]).unwrap();

        let req = json!({"words": ["seat", "check", "toy", "--json"], "cwd": global.to_string_lossy()});
        let ans = seats.call(&Call {
            op: WORDS_OP, request: req.as_object().unwrap(), caller: None, roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(30),
        }).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&ans["lines"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n")).unwrap();
        assert_eq!(doc["state"], "ok", "{doc}");
        let mut facts = serde_json::Map::new();
        facts.insert("records".into(), json!([doc["row"].clone()]));
        let page_toy = fleetd_console::seat_card::dots_of(&fleetd_console::backing::PageData { state: "ok".into(), sources: Vec::new(), facts })
            .unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
        assert_eq!(page_toy.state, "Working", "toy must be live on page: {page_toy:?} row={}", doc["row"]);
        assert_eq!(page_toy.dots.get("beacon").and_then(|d| d["color"].as_str()), Some("red"), "page must see dead inbox watch: {:?}", page_toy.dots);

        let t0 = Instant::now();
        let watcher_toy = seats.dots_reader().unwrap()().unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
        let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        let watcher_warm = seats.dots_reader().unwrap()().unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
        let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[METRIC task_15187_seat_dots] first_ms={first_ms:.1} warm_ms={warm_ms:.1}");

        front.stop();
        drop(_reap);
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(watcher_toy.state, page_toy.state);
        assert_eq!(watcher_toy.dots, page_toy.dots, "watcher != page (watcher={:?} vs page={:?})", watcher_toy.dots, page_toy.dots);
        assert_eq!(watcher_warm.dots, page_toy.dots);
    }
}

use fleetd_seats::duty::StackSeats;

/// Read each live non-retired/non-archived seat's effective release against `live_release` for `fleet q stack` Layer 4
/// (`seats not on the live release`), from the surfaces it runs fleet code through now (SeatsDuty::seat_release_surfaces):
/// a seat whose surfaces all resolve through the estate's live link is current whatever its launch record names; a
/// surface naming another release outright puts it off; a seat nothing reads for is `unknown` with why. Counts go by
/// harness family (the record's `harness`, a vendor CLI's own `cli` beside it). Fails closed (`Err`) when
/// `live_release` is unset/invalid or the proc census did not read complete.
fn read_seat_releases(
    snapshot: &StackSeats,
    seats: &fleetd_seats::SeatsDuty,
    live_release: Option<&str>,
) -> Result<fleetd_bones::stack_pass::layers::SeatReleases, String> {
    let live_release = live_release
        .map(str::trim)
        .filter(|s| fleetd_seats::record::is_release_commit(s))
        .ok_or_else(|| {
            "this front runs from no installed release commit, so seat releases cannot be compared"
                .to_owned()
        })?;
    let mut checked = 0u64;
    let mut off_release = Vec::new();
    let mut unknown = Vec::new();
    let mut families: std::collections::BTreeMap<String, fleetd_bones::stack_pass::layers::FamilyReleases> = Default::default();
    for (seat, rows) in &snapshot.rows {
        if rows.is_empty() {
            continue;
        }
        let rec = snapshot.records.get(seat).map(Arc::as_ref);
        if rec.is_some_and(|record| {
            ["retired", "archived"]
                .iter()
                .any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &serde_json::Value::Bool(false)))
        }) {
            continue;
        }
        checked += 1;
        let text = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let harness = text(rec.and_then(|r| r.get("harness"))).unwrap_or_else(|| "unknown".to_owned());
        let pids = &snapshot.census.by_seat[seat];
        let mains = snapshot.census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child);
        let first_cli = mains.clone().next().map(|r| r.cli.trim()).filter(|s| !s.is_empty()).map(str::to_owned);
        let family = match text(rec.and_then(|r| r.get("cli"))).or(first_cli) {
            Some(cli) if harness == "vendor-cli" => format!("{harness}/{cli}"),
            _ => harness,
        };
        let count = families.entry(family).or_default();
        let pid_starts: Vec<_> = mains.map(|r| (i64::from(r.pid), Some(r.starttime))).collect();
        match seats.seat_release_surfaces(seat, rec, &pid_starts) {
            Err(why) => {
                count.unread += 1;
                unknown.push((seat.clone(), why));
            }
            Ok(surfaces) => match surfaces.iter().find(|s| !s.follows_live && s.sha != live_release) {
                Some(s) => {
                    count.off += 1;
                    off_release.push((seat.clone(), s.sha.clone(), s.surface.clone()));
                }
                None if surfaces.iter().all(|s| s.follows_live) => count.following += 1,
                None => count.pinned_live += 1,
            },
        }
    }
    Ok(fleetd_bones::stack_pass::layers::SeatReleases {
        live_release: live_release.to_owned(),
        checked,
        off_release,
        unknown,
        families: families.into_iter().collect(),
        source: "seat surfaces + proc census".to_owned(),
    })
}

/// An unreadable registered seat is still live and judged; only skip strays and retired seats.
fn stack_member(snapshot: &StackSeats, seat: &str) -> bool {
    snapshot.records.get(seat).map_or_else(|| snapshot.registered.contains(seat), |r| {
        !["retired", "archived"].iter().any(|k| r.get(*k).is_some_and(|v| !v.is_null() && v != &serde_json::Value::Bool(false)))
    })
}

/// How a live seat's processes bind to their spending account or pool.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenBinding {
    /// Native Claude login email or native Codex home name (matched strictly by account membership).
    Account(String),
    /// Proxy seat with a known spending provider/family (never reads the dummy Claude home).
    ProxyProvider(String),
    /// Vendor CLI seat (AGY / Devin) whose spending pool is resolved via planner `spend_evidence` / `draws`.
    VendorFamily(String),
}

/// Duty 2's live rows name the process home, which can differ from the next launch's config_home.
/// For native Claude, reuse `fleetd_seats::who::account_of` (stat-cached `.claude.json` reader, zero hot IO)
/// to read the real login email instead of the generic directory basename (`home` / `fleet-claude-home`).
/// For proxy seats, bind by their known spending provider (failing closed on `proxy` / `UNKNOWN`).
/// For vendor seats (AGY / Devin), bind by their registered family so the planner's canonical resolver maps them.
fn token_binding_with_memo(
    rows: &[serde_json::Value],
    config_home: Option<&str>,
    family: Option<&str>,
    settings: &fleetd_planner::settings::Settings,
    account_memo: &mut std::collections::HashMap<String, Option<String>>,
) -> fleetd_bones::stack_pass::Read<TokenBinding> {
    use fleetd_bones::stack_pass::Read;
    let mut binding: Option<TokenBinding> = None;
    for row in rows {
        let cli = row["cli"].as_str().unwrap_or("");
        let prov = row["provider"].as_str().filter(|p| !p.is_empty());
        let home = row["home"].as_str().filter(|h| !h.is_empty()).or(config_home);
        let one = if cli == "claude" {
            let native = prov.is_some_and(|p| {
                p == fleetd_planner::usageread::NATIVE
                    || fleetd_planner::modes::family_word(p, settings) == "claude"
            });
            if native {
                let acct = match home.filter(|h| !h.is_empty()) {
                    Some(h) => account_memo
                        .entry(h.to_owned())
                        .or_insert_with(|| {
                            fleetd_seats::who::account_of(fleetd_planner::usageread::NATIVE, Some(h))
                        })
                        .clone(),
                    None => None,
                };
                match acct {
                    Some(acct) => {
                        if let Some(email) = fleetd_planner::credhomes::clean_email_str(&acct) {
                            TokenBinding::Account(email)
                        } else if acct.starts_with("unread#") {
                            return Read::Unread("claude home config unread".into());
                        } else if acct.starts_with("corrupt#") {
                            return Read::Unread("claude home config corrupt".into());
                        } else if let Some(email) = home
                            .map(Path::new)
                            .and_then(Path::file_name)
                            .and_then(|n| n.to_str())
                            .and_then(fleetd_planner::credhomes::clean_email_str)
                        {
                            TokenBinding::Account(email)
                        } else {
                            return Read::Unread("claude home has no login account".into());
                        }
                    }
                    None => return Read::Unread("process account unread".into()),
                }
            } else {
                match prov {
                    None | Some("UNKNOWN") | Some("proxy") => {
                        return Read::Unread(
                            "proxy or unknown provider: home does not identify the spending account".into(),
                        );
                    }
                    Some(p) => TokenBinding::ProxyProvider(p.to_owned()),
                }
            }
        } else if cli == "codex" {
            let Some(name) = home.map(Path::new).and_then(Path::file_name).and_then(|n| n.to_str()) else {
                return Read::Unread("process account unread".into());
            };
            TokenBinding::Account(name.to_owned())
        } else if let Some(fam) = family.filter(|f| !f.trim().is_empty()) {
            TokenBinding::VendorFamily(fam.to_owned())
        } else {
            let Some(name) = home.map(Path::new).and_then(Path::file_name).and_then(|n| n.to_str()) else {
                return Read::Unread("process account unread".into());
            };
            TokenBinding::Account(name.to_owned())
        };
        if binding.as_ref().is_some_and(|b| b != &one) {
            return Read::Unread("live processes disagree on account".into());
        }
        binding = Some(one);
    }
    binding.map_or_else(|| Read::Unread("no process account".into()), Read::Known)
}

fn wall_door_state(
    entry: Option<&serde_json::Map<String, serde_json::Value>>,
    now: f64,
    resumer_look_s: f64,
) -> Option<fleetd_bones::stack_pass::PoolState> {
    use fleetd_bones::stack_pass::PoolState;
    use serde_json::Value;
    let w = entry.filter(|w| {
        w.get("resumed").is_none_or(Value::is_null) && w.get("released").is_none_or(Value::is_null)
    })?;
    let since = w.get("since").and_then(Value::as_f64).or_else(|| w.get("rest_at").and_then(Value::as_f64));
    let until = w.get("resume_at").and_then(Value::as_f64)
        .or_else(|| w.get("until").and_then(Value::as_f64))
        .filter(|v| v.is_finite() && *v > 0.0);
    // An entry whose stated end is already past, plus one look of the wall-door resumer,
    // is no wall for this layer: fall through to what the pool itself reads.
    if until.is_some_and(|end| now > end + resumer_look_s.max(0.0)) {
        return None;
    }
    Some(PoolState::Walled { since, until })
}

fn pool_state_of(
    p: &fleetd_planner::pools::Pool,
    now: f64,
) -> fleetd_bones::stack_pass::Read<fleetd_bones::stack_pass::PoolState> {
    use fleetd_bones::stack_pass::{PoolState, Read};
    use serde_json::Value;
    if p.why.is_some() || !p.quota_known {
        return Read::Unread("pool quota unread or stale".into());
    }
    if p.spent || p.remaining_pct.is_some_and(|pct| pct <= 0.0) {
        if !p.past_reset_unread.is_empty() {
            return Read::Unread("pool floor cannot prove depletion after unread resets".into());
        }
        // measured_at dates the sample, not the start of the wall. Only the park above dates that episode.
        // Only a future walled_until states a reset, matching fleetd_planner::modes::Pool::walled_until (> now).
        let until = [
            p.pace_reset_h.filter(|h| h.is_finite() && *h >= 0.0).map(|h| now + h * 3600.0),
            p.reset_h.filter(|h| h.is_finite() && *h >= 0.0).map(|h| now + h * 3600.0),
            p.room
                .get("walled_until")
                .and_then(Value::as_f64)
                .filter(|until| until.is_finite() && *until > now),
        ]
        .into_iter()
        .flatten()
        .reduce(f64::min);
        return Read::Known(PoolState::Walled { since: None, until });
    }
    if p.remaining_pct.is_some_and(|pct| pct > 0.0) {
        Read::Known(PoolState::Room)
    } else {
        Read::Unread("pool remaining quota unread".into())
    }
}

fn token_pool_from_account(
    account: &fleetd_bones::stack_pass::Read<String>,
    family: Option<&str>,
    park: Option<&serde_json::Map<String, serde_json::Value>>,
    pools: &Result<Vec<fleetd_planner::pools::Pool>, String>,
    settings: &fleetd_planner::settings::Settings,
    now: f64,
    resumer_look_s: Option<f64>,
) -> fleetd_bones::stack_pass::Read<fleetd_bones::stack_pass::PoolState> {
    use fleetd_bones::stack_pass::Read;
    let look_s = resumer_look_s
        .or_else(|| settings.number(fleetd_seats::walldoor::LOOK_KEY))
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(60.0);
    if let Some(parked) = wall_door_state(park, now, look_s) {
        return Read::Known(parked);
    }
    let Read::Known(account) = account else { return Read::Unread("process account unread".into()) };
    let pools = match pools {
        Ok(pools) => pools,
        Err(_) => return Read::Unread("planner pools unread".into()),
    };
    match fleetd_planner::reading::resolve_token_pool("", None, Some(account), family, None, pools, settings) {
        fleetd_planner::reading::TokenPoolMatch::Matched { pool, .. } => pool_state_of(pool, now),
        fleetd_planner::reading::TokenPoolMatch::Unmatched(why) => Read::Unread(why.into()),
    }
}

fn seat_key(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_ascii() {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_lowercase()
    }
}

fn claim_ref_holders_map(row: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
    row.get("refs")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|r| r.len() >= 8 && r.as_bytes()[..8].eq_ignore_ascii_case(b"claimed:"))
        .map(|r| r[8..].trim())
        .collect()
}

#[derive(Default)]
struct SeatTokenWork {
    runnable: bool,
    same_seat: bool,
    unknown: bool,
}

/// Single-pass O(T) index of open task rows into per-seat `(has_work, rerouted)` answers for Layer 6
/// (`tokens`), replacing the O(S * T) per-seat scan + full `tasks.open_rows()` `Value::Object` clones.
type TokenWorkMap = std::collections::HashMap<String, SeatTokenWork>;

fn ingest_token_work(
    by_seat: &mut TokenWorkMap,
    row: &serde_json::Map<String, serde_json::Value>,
    now: f64,
    lift_max_s: f64,
) {
        use fleetd_tasks::places::{row_placement_map, RowPlacement};
        use serde_json::Value;

        let owner_key = row
            .get("owner")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(seat_key);
        let placement = row_placement_map(row, now);
        let has_placed = row.get("placed").is_some_and(|v| !v.is_null());
        let hold = fleetd_tasks::actuator::standdown_hold_map(row, now, lift_max_s);
        let holders = if matches!(placement, RowPlacement::None) && !has_placed {
            Some(claim_ref_holders_map(row))
        } else {
            None
        };

        // 1. Non-owner seats holding a live placement or unplaced `claimed:<seat>` ref on this row.
        let mut mark_holder = |dest: &str| {
            let key = seat_key(dest);
            if owner_key.as_deref() == Some(key.as_str()) {
                return;
            }
            match hold {
                Some((_, false)) => {}
                Some((_, true)) => {
                    let st = by_seat.entry(key).or_default();
                    st.runnable = true;
                    st.unknown = true;
                }
                None => {
                    let st = by_seat.entry(key).or_default();
                    st.runnable = true;
                    st.same_seat = true;
                }
            }
        };
        match placement {
            RowPlacement::Live(dest) => mark_holder(dest),
            RowPlacement::None if !has_placed => {
                if let Some(ref hs) = holders {
                    for h in hs {
                        if !h.is_empty() {
                            mark_holder(h);
                        }
                    }
                }
            }
            _ => {}
        }

        // 2. Owner seat's own custody / reroute classification.
        let Some(owner) = owner_key else { return };
        if matches!(placement, RowPlacement::Held) {
            return;
        }
        match hold {
            Some((_, false)) => return,
            Some((_, true)) => {
                let st = by_seat.entry(owner).or_default();
                st.runnable = true;
                st.unknown = true;
                return;
            }
            None => {}
        }
        let st = by_seat.entry(owner.clone()).or_default();
        match placement {
            RowPlacement::Held => {}
            RowPlacement::Live(dest) if seat_key(dest) == owner => {
                st.runnable = true;
                st.same_seat = true;
            }
            RowPlacement::Live(_) => {
                st.runnable = true;
            }
            RowPlacement::None if has_placed => {
                st.runnable = true;
                st.unknown = true;
            }
            RowPlacement::None => {
                st.runnable = true;
                let hs = holders.as_deref().unwrap_or(&[]);
                if hs.is_empty() || hs.iter().any(|h| !h.is_empty() && seat_key(h) == owner) {
                    st.same_seat = true;
                } else if hs.iter().any(|h| h.is_empty()) {
                    st.unknown = true;
                }
            }
        }
}

fn token_work_for(
    by_seat: &TokenWorkMap,
    seat: &str,
) -> (fleetd_bones::stack_pass::Read<bool>, fleetd_bones::stack_pass::Read<bool>) {
        use fleetd_bones::stack_pass::Read;
        let Some(st) = by_seat.get(&seat_key(seat)) else {
            return (Read::Known(false), Read::Known(false));
        };
        if !st.runnable {
            return (Read::Known(false), Read::Known(false));
        }
        if st.same_seat {
            return (Read::Known(true), Read::Known(false));
        }
        if st.unknown {
            return (Read::Known(true), Read::Unread("owned work placement custody unread".into()));
        }
        (Read::Known(true), Read::Known(true))
}

use fleetd_seats::tiers::{load_tier_table_shared, seat_tier_from_table};

/// Live Layer 6 (`tokens`) reading: per live seat's account, pool/wall state, runnable work/reroute, and switch pass log.
fn read_tokens_reading(
    global: &Path,
    snapshot: &StackSeats,
    planner: &fleetd_planner::Planner,
    tasks: &fleetd_tasks::Tasks,
    setting: &residentpasses::Setting,
    now: f64,
) -> Result<fleetd_bones::stack_pass::TokensReading, String> {
    use fleetd_bones::stack_pass::{read_switch_pass, Read, TokenSeat, TokensReading};
    use serde_json::Value;
    let held = planner.resident().held();
    let fallback_settings;
    let planner_settings = match &held.inputs.settings {
        Ok(s) => s,
        Err(_) => {
            fallback_settings = fleetd_planner::settings::Settings::empty();
            &fallback_settings
        }
    };
    let lift_max_s = fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S;
    let tier_table = load_tier_table_shared(global);
    let door_entries = fleetd_seats::walldoor::Door::new(global).held_shared();
    let resumer_look_s = setting
        .num(fleetd_seats::walldoor::LOOK_KEY)
        .or_else(|| planner_settings.number(fleetd_seats::walldoor::LOOK_KEY))
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(60.0);
    let rest_dir = fleetd_seats::lifecycle::rest_dir(global);
    let mut work_index = TokenWorkMap::new();
    let open_tasks_ok = tasks.visit_open_rows(|row| ingest_token_work(&mut work_index, row, now, lift_max_s));
    let mut account_memo = std::collections::HashMap::new();
    let mut token_seats = Vec::with_capacity(snapshot.rows.len());
    for (seat, rows) in &snapshot.rows {
        if rows.is_empty() || !stack_member(snapshot, seat) { continue; }
        let rec = snapshot.records.get(seat).map(Arc::as_ref);
        let reg_seat = held.inputs.register.as_ref().ok().and_then(|reg| reg.get(seat));
        let family = reg_seat
            .and_then(|s| s.family.as_deref().ok())
            .or_else(|| rec.and_then(|r| r.get("family")).and_then(Value::as_str).filter(|f| !f.is_empty()));
        let rec_val = || {
            rec.cloned()
                .map(Value::Object)
                .or_else(|| reg_seat.and_then(|s| s.record.clone()))
        };
        let wd = door_entries.as_deref().and_then(|m| m.get(seat)).and_then(Value::as_object);
        let binding = token_binding_with_memo(
            rows,
            rec.and_then(|r| r.get("config_home")).and_then(Value::as_str),
            family,
            planner_settings,
            &mut account_memo,
        );
        let vendor_wall = || wall_door_state(wd, now, resumer_look_s).or_else(|| {
            held.room.stated_seat_walls.get(seat).map(|&until| {
                fleetd_bones::stack_pass::PoolState::Walled { since: None, until }
            })
        });
        let provider_pool = |kind: &str, provider: &str| {
            use fleetd_planner::reading::{resolve_token_pool, TokenPoolMatch};
            let want = fleetd_planner::modes::family_word(provider, planner_settings);
            let fallback_label = format!("{kind}:{want}");
            if let Some(parked) = vendor_wall() {
                return (Read::Known(fallback_label), Read::Known(parked));
            }
            let Ok(pools) = &held.room.pools else {
                return (Read::Known(fallback_label), Read::Unread("planner pools unread".into()));
            };
            match resolve_token_pool(
                seat, rec_val().as_ref(), None, Some(provider), held.room.agy_ambient_account.as_deref(), pools, planner_settings,
            ) {
                TokenPoolMatch::Matched { pool, account_label } => (
                    Read::Known(account_label.unwrap_or(fallback_label)),
                    pool_state_of(pool, now),
                ),
                TokenPoolMatch::Unmatched(why) => {
                    if why == "no pool matches this seat's account" {
                        let tier_fams: Vec<&str> = [Some(want.as_str()), Some(provider), family].into_iter().flatten().collect();
                        if seat_tier_from_table(&tier_table, seat, &tier_fams) == Some("always-on") {
                            return (Read::Known(format!("tier3:{want}")), Read::Known(fleetd_bones::stack_pass::PoolState::Room));
                        }
                    }
                    (Read::Known(fallback_label), Read::Unread(why.into()))
                }
            }
        };
        let (account_raw, pool) = match binding {
            Read::Unread(why) => (
                Read::Unread(why),
                wall_door_state(wd, now, resumer_look_s)
                    .map_or_else(|| Read::Unread("process account unread".into()), Read::Known),
            ),
            Read::Known(TokenBinding::Account(acct)) => {
                let raw = Read::Known(acct);
                let pool = token_pool_from_account(&raw, family, wd, &held.room.pools, planner_settings, now, Some(resumer_look_s));
                (raw, pool)
            }
            Read::Known(TokenBinding::ProxyProvider(prov)) => provider_pool("proxy", &prov),
            Read::Known(TokenBinding::VendorFamily(fam)) => provider_pool("vendor", &fam),
        };
        // The stack prints this field. Keep login addresses inside the producer, as the pool publisher does.
        let account = match account_raw {
            Read::Known(label) => Read::Known(fleetd_planner::credhomes::login_digest(&label)),
            other => other,
        };
        let (has_work, rerouted) = match &open_tasks_ok {
            Ok(()) => token_work_for(&work_index, seat),
            Err(why) => (Read::Unread(why.clone()), Read::Unread("tasks unread".into())),
        };
        let resting = match fleetd_seats::wake::read::rest_record_in(&rest_dir, seat) {
            fleetd_seats::wake::Reader::Read(rec) => Read::Known(!fleetd_seats::wake::rest::over(&rec, now)),
            fleetd_seats::wake::Reader::Absent => Read::Known(false),
            fleetd_seats::wake::Reader::Unknown(why) => Read::Unread(format!("rest record would not read ({why})")),
        };
        token_seats.push(TokenSeat { seat: seat.clone(), account, pool, has_work, rerouted, resting });
    }
    let switch_last = read_switch_pass(global, fleetd_planner::autoswitch::LOG_FILE);
    // Proven by what reads, never by a failure to read: settings that read, pools that read and are empty, and a
    // homes folder that is absent or lists and holds no login.
    let nothing_to_switch = held.inputs.settings.is_ok()
        && (planner_settings.text("usage.meters") == "none"
            || (held.room.pools.as_ref().is_ok_and(Vec::is_empty) && no_login_held(planner_settings)));
    Ok(TokensReading { seats: token_seats, switch_last, nothing_to_switch })
}

/// Whether this host holds no Claude login, as far as that can be proven: `quota.claude_homes` is absent or lists.
fn no_login_held(settings: &fleetd_planner::settings::Settings) -> bool {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else { return false };
    let spelled = settings.text("quota.claude_homes");
    let homes = spelled.strip_prefix("~/").map_or_else(|| PathBuf::from(&spelled), |rest| home.join(rest));
    let listed = match std::fs::read_dir(&homes) {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    listed && fleetd_planner::usageread::accounts(settings, &home, &[]).is_empty()
}

/// The memory layer's fold-window leg: each live seat's newest session transcript size (`fleetd_bones::stack_pass::SessionSize`),
/// read from its record's `config_home` and `session` without reading the transcript; a size the metadata refuses is
/// UNKNOWN for that seat, never a guessed number.
fn read_session_sizes(snapshot: &StackSeats) -> fleetd_bones::stack_pass::Read<Vec<fleetd_bones::stack_pass::SessionSize>> {
    use fleetd_bones::stack_pass::{Read, SessionSize};
    use serde_json::Value;
    let mut out = Vec::with_capacity(snapshot.rows.len());
    for (seat, rows) in &snapshot.rows {
        if rows.is_empty() { continue; }
        let rec = snapshot.records.get(seat).map(Arc::as_ref);
        if rec.is_some_and(|r| ["retired", "archived"].iter().any(|k| r.get(*k).is_some_and(|v| !v.is_null() && v != &Value::Bool(false)))) {
            continue;
        }
        let text = |k: &str| rec.and_then(|r| r.get(k)).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (home, session) = (text("config_home"), text("session"));
        let bytes = match (home, session) {
            (Some(home), Some(session)) => match fleetd_seats::facts::newest_transcript(home, session) {
                Some(path) if fleetd_infra::transcript::is_packed(&path) => Read::Unread("the session transcript is packed, so its size here is not the session's".into()),
                Some(path) => match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.file_type().is_file() => Read::Known(meta.len()),
                    Ok(_) => Read::Unread("the session transcript is not a regular file".into()),
                    Err(e) => Read::Unread(format!("the session transcript did not stat ({e})")),
                },
                None => Read::Unread("no session transcript under the seat's config home".into()),
            },
            _ => Read::Unread("the seat record names no config_home and session".into()),
        };
        out.push(SessionSize { seat: seat.clone(), session: session.unwrap_or_default().to_owned(), bytes });
    }
    Read::Known(out)
}

fn comms_walled_until(entry: Option<&serde_json::Value>) -> Option<f64> {
    fleetd_seats::walldoor::Door::comms_walled_until_of(entry)
}

/// Live Layer 7 (`comms`) reading: per live seat's wake path (the beacon census's light way) and how many addressed
/// rows it owes, with the oldest one's time and id.
fn read_comms_seats(
    snapshot: &StackSeats,
    seats: &fleetd_seats::SeatsDuty,
    beacons: &fleetd_chat::beaconcensus::BeaconReader,
    chat: &fleetd_chat::ChatDuty,
    now: f64,
) -> Result<Vec<fleetd_bones::stack_pass::CommsSeat>, String> {
    use fleetd_bones::stack_pass::{CommsSeat, Read};
    let names: Vec<_> = snapshot.rows.iter().filter(|(seat, rows)| !rows.is_empty() && stack_member(snapshot, seat))
        .map(|(seat, _)| seat.clone()).collect();
    let wake_map = beacons(&names, now);
    let active_names: Vec<String> = names
        .iter()
        .filter(|seat| {
            !matches!(
                wake_map.get(*seat).and_then(|o| o.as_ref()),
                Some((verdict, _)) if verdict == "RESTING"
            )
        })
        .cloned()
        .collect();
    let owed_map = chat.comms_owed(&active_names);
    // The state word `fleet seat availability` prints, over duty 2's ONE census walk (`SeatsDuty::verdicts`, the
    // cached read a standing pass takes): a seat mid-turn takes its rows at its next tool call, so its DEAF wake path
    // says nothing is wrong while it works. A seat whose state does not read carries why and never an all-clear.
    let states = seats.verdicts(&names);
    let door_entries = fleetd_seats::walldoor::Door::new(seats.global()).held_shared();
    Ok(names
        .into_iter()
        .map(|seat| {
            let wake = match wake_map.get(&seat).and_then(|o| o.as_ref()) {
                Some((verdict, _)) => Read::Known(verdict.clone()),
                None => Read::Unread("beacon wake path unread".into()),
            };
            let in_a_turn = match states.get(&seat) {
                Some(Ok(word)) => Read::Known(word.eq_ignore_ascii_case(fleetd_seats::state::WORKING)),
                Some(Err(why)) => Read::Unread(format!("seat state would not read ({why})")),
                None => Read::Unread("seat state unread".into()),
            };
            let owed = if matches!(&wake, Read::Known(w) if w == "RESTING") {
                Read::Known(None)
            } else {
                match owed_map.get(&seat) {
                    Some(Ok(counted)) => Read::Known(counted.clone()),
                    Some(Err(why)) => Read::Unread(why.clone()),
                    None => Read::Unread("owed rows unread".into()),
                }
            };
            let walled_until = comms_walled_until(door_entries.as_deref().and_then(|m| m.get(&seat)));
            CommsSeat { seat, wake, owed, in_a_turn, walled_until }
        })
        .collect())
}

/// The open task that answers a land breach: the one citing its episode id among its refs whose due holds it longest.
fn land_routes(tasks: &Arc<fleetd_tasks::Tasks>) -> fleetd_bones::stack_pass::wake::LandRoutes {
    use fleetd_bones::stack_pass::wake::{LandRoutes, Route};
    let tasks = Arc::clone(tasks);
    LandRoutes::new(move |episode| {
        let cites = |row: &serde_json::Map<String, serde_json::Value>| {
            matches!(row.get("state").and_then(serde_json::Value::as_str), Some("open" | "active"))
                && row.get("refs").and_then(serde_json::Value::as_array).is_some_and(|refs| refs.iter().any(|r| r.as_str() == Some(episode)))
        };
        let rows = tasks.rows_where(cites)?;
        let route = |row: &serde_json::Value| Some(Route { at: row["created"].as_f64()?, due: row["due"].as_f64()? });
        Ok(rows.iter().filter_map(route).max_by(|a, b| a.due.total_cmp(&b.due)))
    })
}

/// Resolve a candidate seat to its live roster name, returning `None` when gone or not on the roster.
fn overdue_roster_seat(
    chat: &Arc<fleetd_chat::ChatDuty>,
    seats: &Arc<fleetd_seats::SeatsDuty>,
) -> readiness::SeatOnRoster {
    let chat = Arc::clone(chat);
    let seats = Arc::clone(seats);
    Arc::new(move |seat: &str| {
        let name = seat.trim();
        if name.is_empty() {
            return None;
        }
        let resolved = seats
            .current_name_of()(name)
            .and_then(Result::ok)
            .unwrap_or_else(|| name.to_owned());
        (fleetd_chat::roster::on_roster(chat.store(), &resolved) == Some(true)).then_some(resolved)
    })
}

/// Resolve a `flip_row` task's owner seat for overdue default-off switch paging:
/// uses `record::owner_of` (filtering display placeholders such as `UNOWNED` and `-`)
/// and falls through unless the seat (or its current renamed name) is on the roster.
fn overdue_task_owner(
    tasks: &Arc<fleetd_tasks::Tasks>,
    chat: &Arc<fleetd_chat::ChatDuty>,
    seats: &Arc<fleetd_seats::SeatsDuty>,
) -> readiness::TaskOwner {
    let owner_tasks = Arc::clone(tasks);
    let on_roster = overdue_roster_seat(chat, seats);
    Arc::new(move |id: &str| {
        let row = owner_tasks.row(id).ok().flatten()?;
        let owner = fleetd_tasks::record::owner_of(&row);
        if owner.is_empty() {
            return None;
        }
        on_roster(owner)
    })
}

/// The served front's sources for the stack's layers above the hub (fleetd_bones::stack_pass::layers): the fab client's
/// capacity read, the log of the landing system, git over the checkout the release follower builds from
/// (`release.follow.repo`) against the release this front runs from, live seats' launch `release_commit` records
/// against that same release, the board's own reader of the NO ANSWER ledger, and the four
/// Maslow needs/esteem sensors (tokens, comms, memory, esteem).
#[allow(clippy::too_many_arguments)]
fn stack_layer_sources(
    global: &Path,
    state_root: &Path,
    fleet_setting: &residentpasses::Setting,
    seats: &Arc<fleetd_seats::SeatsDuty>,
    planner: &Arc<fleetd_planner::Planner>,
    tasks: &Arc<fleetd_tasks::Tasks>,
    chat: &Arc<fleetd_chat::ChatDuty>,
    census_reads: &Arc<fleetd_chat::beaconcensus::SeatsReads>,
    promise: readiness::Sample,
) -> fleetd_bones::stack_pass::layers::Sources<Result<StackSeats, String>> {
    use fleetd_bones::stack_pass::layers::{self, source, DefaultOffCensus, OverdueSwitch, RetryRecord, Sources};
    use serde_json::Value;
    let repo = tick::expand(&fleet_setting.text("release.follow.repo").unwrap_or_default(), global);
    let release = phase::own_release_root().and_then(|r| r.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    let catalog_tree = release.clone().map(|r| format!("release {r} (this binary's baked catalogs)"));
    let routes_global = global.to_path_buf();
    // The routes layer excuses a client socket timeout whose caller the front answered after it: the calls this front
    // recorded, and the identities that name each seat's principal and seat ids.
    /// Maximum bytes read from a front-record hour file when excusing client timeouts.
    const ROUTES_RETRY_READ_BYTES: u64 = 1_048_576;
    let retries = std::sync::Mutex::new(RetryRecord::new(recorder::Paths::for_front(global, state_root).folder).with_read_max(ROUTES_RETRY_READ_BYTES));
    let (ids_root, ids_global) = (state_root.to_path_buf(), global.to_path_buf());
    let identities: std::sync::OnceLock<auth::Identities> = std::sync::OnceLock::new();
    let off_settings = fleet_setting.clone();
    let engine_off_global = global.to_path_buf();
    let engine_off_setting = fleet_setting.clone();
    let task_owner = overdue_task_owner(tasks, chat, seats);
    let on_roster = overdue_roster_seat(chat, seats);
    let meter = readiness::Meter::new(global, &repo, release.clone(), fleet_setting.clone(), promise)
        .with_task_owner(task_owner)
        .with_seat_on_roster(on_roster);
    let seats_for_releases = Arc::clone(seats);
    let seat_release_sha = release.clone();
    let (tokens_global, tokens_planner, tokens_tasks, tokens_setting) = (
        global.to_path_buf(),
        Arc::clone(planner),
        Arc::clone(tasks),
        fleet_setting.clone(),
    );
    let (comms_seats, comms_beacons, comms_chat) = (
        Arc::clone(seats),
        chat.beacon_reader(Arc::clone(census_reads)),
        Arc::clone(chat),
    );
    let memory_global = global.to_path_buf();
    let esteem_global = global.to_path_buf();
    let (memory_seats, memory_setting) = (Arc::clone(seats), fleet_setting.clone());
    Sources {
        fab: Some(layers::fab_never_used(layers::fab_client(), global.join(".state/utilization.jsonl"))),
        fab_bind: Some(layers::fabbind_probe(global.to_path_buf())),
        land: Some(fleetd_gates::land::next::stack_pace(global.parent().unwrap_or(global).to_path_buf(), repo.clone())),
        // A front not running from an installed release has no release commit to measure: the layer says so.
        live: Some(match release {
            Some(r) => {
                let estate = tick::follower_settings(global, 0).estate_root;
                layers::git_live(repo.clone(), r, move |release| {
                    fleetd_release::release_follower::on_trial(&estate).filter(|(_, to, _)| to == release).map(|(from, _, at)| (from, at as f64))
                })
            }
            None => source(|_, _| Err("this front runs from no installed release, so no release commit to measure".to_owned())),
        }),
        seat_releases: Some(Arc::new(move |snapshot, _| {
            read_seat_releases(snapshot.as_ref().map_err(Clone::clone)?, &seats_for_releases, seat_release_sha.as_deref())
        })),
        routes: Some(source(move |_, now| {
            let v = fleetd_console::unanswered::unanswered_at(&routes_global, now);
            let ids_of = |seat: &str| {
                let ids = identities.get_or_init(|| auth::Identities::at(&ids_root, &ids_global));
                ids.by_name(seat).map_or_else(Vec::new, |id| std::iter::once(id.principal_id.clone()).chain(id.seat_id.clone()).collect())
            };
            layers::routes_reading(&v, &mut retries.lock().unwrap_or_else(|e| e.into_inner()), ids_of, now)
        })),
        tokens: Some(Arc::new(move |snapshot, now| {
            read_tokens_reading(&tokens_global, snapshot.as_ref().map_err(Clone::clone)?, &tokens_planner, &tokens_tasks, &tokens_setting, now)
        })),
        comms: Some(Arc::new(move |snapshot, now| {
            read_comms_seats(snapshot.as_ref().map_err(Clone::clone)?, &comms_seats, &comms_beacons, &comms_chat, now)
        })),
        memory: Some(source(move |s, now| {
            Ok(fleetd_bones::stack_pass::read_memory(&memory_global, &s.needs, 1 << 20, now))
        })),
        session_sizes: Some(Arc::new(|snapshot, _| Ok(match snapshot {
            Ok(live) => read_session_sizes(live),
            Err(why) => fleetd_bones::stack_pass::Read::Unread(why.clone()),
        }))),
        seat_memory: Some(Arc::new(move |snapshot, _| {
            let words = memory_setting.value(fleetd_seats::seatmem::CEILING_KEY);
            let words: Vec<String> = words.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            Ok(fleetd_seats::seatmem::sizes(&memory_seats, snapshot.as_ref().map_err(Clone::clone)?, &fleetd_seats::seatmem::ceilings(&words)))
        })),
        esteem: Some(source(move |_, _| {
            Ok(fleetd_bones::stack_pass::read_esteem(&esteem_global, 1 << 20))
        })),
        settings_owed: Some(layers::git_settings_owed(repo.clone())),
        lanes: Some(layers::git_lanes(repo)),
        rooms: Some(layers::gc_rooms(global.to_path_buf())),
        default_off: Some(source(move |_, now| {
            let mut c = off_settings.off_census(now, catalog_tree.as_deref())?;
            c.engine = engine_off(&engine_off_global, &engine_off_setting, now);
            Ok(DefaultOffCensus {
                switches: c.switches,
                judged: c.judged.to_string(),
                plain: c.plain(),
                readiness: Some(meter.read(&c, now)),
                overdue: c
                    .overdue
                    .into_iter()
                    .map(|r| OverdueSwitch { product: r.product, key: r.key, why: r.why })
                    .collect(),
                engine: c
                    .engine
                    .into_iter()
                    .map(|r| layers::EngineOffSwitch { project: r.project, key: r.key, since: r.since, why: r.why, overdue: r.overdue })
                    .collect(),
                source: c.source,
                tree: c.tree,
            })
        })),
    }
}

pub fn engine_off(
    global: &Path,
    setting: &residentpasses::Setting,
    now: f64,
) -> Vec<fleetd_store::settings::off_census::EngineOff> {
    let projects = setting.value(fleetd_land::project::PROJECTS);
    let Some(words) = projects.as_array() else { return Vec::new() };
    let names: Vec<String> = words
        .iter()
        .filter_map(|w| w.as_str()?.split_once('=').map(|(n, _)| n.trim().to_owned()))
        .filter(|n| !n.is_empty())
        .collect();
    // `global` is already `<fleet_home>/_global` (listen::roots), and the project files live under its `land`
    // folder (lands::FOLDER); desk::DIR is `_global/land` from the fleet home, so it would double the `_global`.
    let land = global.join(fleetd_land::lands::FOLDER);
    let store = global.join(".state").join("engine-off-dates.json");
    let now_s = now as i64;
    let docs: Vec<serde_json::Value> = names
        .iter()
        .filter_map(|name| {
            let bytes = fleetd_infra::fs::read_regular(&land.join(format!("{name}.json"))).ok()?;
            serde_json::from_slice::<serde_json::Value>(&bytes).ok()
        })
        .collect();
    let shared = fleetd_infra::fs::read_regular(&land.join(fleetd_land::off::SHARED_OFF_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let doc_refs: Vec<&serde_json::Value> = docs.iter().collect();
    // Read the keep from its one small file at each look: a restart mid-off keeps the first look that saw it off, as
    // the readiness meter's dates do in switch-dates.json. A file that does not read starts the current offs at now.
    let held = read_engine_off_keep(&store);
    let mut next_held = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for sw in fleetd_land::off::off_switches_across(&doc_refs, shared.as_ref()) {
        let first = held
            .get(&sw.name)
            .copied()
            .or_else(|| {
                held.iter()
                    .filter(|(k, _)| k.split_once(' ').is_some_and(|(_, n)| n == sw.name))
                    .map(|(_, &ts)| ts)
                    .min()
            })
            .unwrap_or(now_s);
        next_held.insert(sw.name.clone(), first);
        out.push(fleetd_store::settings::off_census::EngineOff {
            project: String::new(),
            key: sw.name,
            since: first,
            why: sw.why,
            overdue: false,
        });
    }
    write_engine_off_keep(&store, &next_held);
    fleetd_store::settings::off_census::judge_engine_off(out, now)
}

/// The engine's first-seen-off keep: each off number to the epoch seconds the first look saw it off, read from and
/// written to `<global>/.state/engine-off-dates.json` beside the census's other dates (switch-dates.json), so a
/// restart mid-off keeps the first look that saw it. A file that does not read is an empty keep, never a refusal.
fn read_engine_off_keep(store: &Path) -> std::collections::BTreeMap<String, i64> {
    let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(store, 1 << 20, false) else { return std::collections::BTreeMap::new() };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return std::collections::BTreeMap::new() };
    let Some(serde_json::Value::Object(map)) = value.get("rows") else { return std::collections::BTreeMap::new() };
    map.iter()
        .filter_map(|(k, v)| v.as_i64().map(|at| (k.clone(), at)))
        .collect()
}

/// Write the keep atomically, as `switch_arrivals::keep` writes its own file: a write that fails costs the next look
/// the keep and nothing else.
fn write_engine_off_keep(store: &Path, rows: &std::collections::BTreeMap<String, i64>) {
    let Ok(bytes) = serde_json::to_vec(&serde_json::json!({ "rows": rows })) else { return };
    if fleetd_infra::fs::create_private_dirs(store.parent().unwrap_or(store)).is_ok() {
        let _ = fleetd_infra::fs::replace_unsynced(store, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

fn seat_births_resolver(
    seats: Arc<fleetd_seats::SeatsDuty>,
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
) -> fleetd_bones::stack_pass::births::SeatOf {
    use fleetd_bones::stack_pass::births;
    let (global, state_root, chat_dir) =
        (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
    Arc::new(move |unit| {
        let mut names = std::collections::BTreeSet::new();
        let register = fleetd_seats::record::Register::new(
            state_root.join("seats"),
            global.join("seats"),
        )
        .with_global_dir(global.clone());
        // The names only: the look asks once per unit over a per-parent bar, so no record is read for it.
        if let Ok(registered) = register.names() {
            names.extend(registered);
        }
        if let Ok(view) = fleetd_seats::record::read_roster_view(&chat_dir, fleetd_seats::record::now_epoch() as i64) {
            names.extend(view.live);
        }
        if let Ok(entries) = std::fs::read_dir(global.join("seats")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("claude").is_dir() {
                    names.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        let panes = if unit.starts_with(births::PANE_SCOPE) {
            Some(pane_scopes(&seats))
        } else {
            None
        };
        births::seat_of(unit, &names, panes.as_ref(), Some(&global))
    })
}

/// Live non-child main-process PIDs of `seat` from duty 2's seat census (`!r.child && mine.contains(&r.pid)`):
/// shared by `look::bind_seat_mains` (cached census) and `wake::mount_bar` (fresh census before SIGSTOP).
fn seat_main_pids(census: &fleetd_seats::census::Census, seat: &str) -> std::collections::BTreeSet<u64> {
    let mine = census
        .by_seat
        .get(seat)
        .or_else(|| census.by_seat.iter().find(|(k, _)| k.eq_ignore_ascii_case(seat)).map(|(_, v)| v))
        .cloned()
        .unwrap_or_default();
    census
        .rows
        .iter()
        .filter(|r| !r.child && mine.contains(&r.pid))
        .filter_map(|r| u64::try_from(r.pid).ok())
        .collect()
}

fn pane_scopes(seats: &fleetd_seats::SeatsDuty) -> fleetd_bones::stack_pass::births::PaneCensus {
    use fleetd_bones::stack_pass::births::PANE_SCOPE;
    // The held census (30 s), as the seat mains read it: a fresh /proc walk per pane scope was most of the hub look.
    let census = seats.walk_census_cached();
    let mut out = fleetd_bones::stack_pass::births::PaneCensus::new();
    for (seat, pids) in &census.by_seat {
        for pid in pids {
            let Ok(raw) = fleetd_infra::fs::read_regular(std::path::Path::new(&format!("/proc/{pid}/cgroup"))) else { continue };
            let text = String::from_utf8_lossy(&raw);
            let leaf = text.trim_end().rsplit('/').next().unwrap_or_default();
            if !leaf.starts_with(PANE_SCOPE) {
                continue;
            }
            out.entry(leaf.to_owned()).or_default().insert(seat.clone());
        }
    }
    out
}

fn default_grants(global: &Path) -> fleetd_seats::DefaultGrantsFn {
    use fleetd_seats::identity::{self, MapSettings, DEFAULT_GRANTS};
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    let product = Product::fleet(global, None, Catalog::shipped_fleet_arc());
    Arc::new(move || {
        let mut settings = MapSettings::new();
        if let Some((value, _source)) = product.lookup(DEFAULT_GRANTS, None) {
            settings.set(DEFAULT_GRANTS, val::to_serde(&value));
        }
        identity::defaults_read(&settings, &identity::catalog())
    })
}

fn width_rows(tasks: &Arc<fleetd_tasks::Tasks>, global: &Path) -> fleetd_planner::width::Tasks {
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    Arc::new(move || {
        let st = fleetd_tasks::settings::Settings::load(&root)?;
        let (rows, routed) = fold.task_union(&st)?;
        Ok(fleetd_planner::width::Union { rows, routed })
    })
}

fn width_rows_hook(tasks: &Arc<fleetd_tasks::Tasks>, global: &Path) -> fleetd_planner::width::HookTasks {
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    Arc::new(move || {
        let st = fleetd_tasks::settings::Settings::load(&root)?;
        Ok(fold
            .task_union_nonblocking(&st)?
            .map(|(rows, routed)| fleetd_planner::width::Union { rows, routed }))
    })
}

fn escalation(global: &Path) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    escalation_at(fleet_home, fab_home)
}

/// Why a seat cannot answer now (duty 2's rest, wall and archive records and the chat roster), as duty 5's choice of whom a
/// duty asks reads it (`fleetd_bones::holder`).
pub(crate) fn away(global: &Path, chat_dir: &Path) -> fleetd_bones::holder::Away {
    let (global, chat_dir) = (global.to_path_buf(), chat_dir.to_path_buf());
    Arc::new(move |seat: &str| fleetd_seats::lead::away(&global, &chat_dir, seat, fleetd_store::time::now()))
}

/// Whose a path is by the seat records, for a duty no setting names a seat for (`fleetd_bones::holder`).
pub(crate) fn keeper(global: &Path) -> fleetd_bones::holder::Keeper {
    let global = global.to_path_buf();
    Arc::new(move |path: &str| fleetd_seats::realms::keeper_of(&global, None, &[path]))
}

fn escalation_at(fleet_home: std::path::PathBuf, fab_home: std::path::PathBuf) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
    let tree = phase::own_release_root();
    Arc::new(move || fleetd_gates::escalation::lead(&fleet_home, &fab_home, tree.as_deref()))
}

fn bnw(
    bones: &fleetd_bones::Bones,
    tasks: &Arc<fleetd_tasks::Tasks>,
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    stands: &fleetd_gates::watch::stand::Held,
) -> Result<(), String> {
    // The union's own files, read through the resident's settings reader so an override that does not decode
    // leaves the defaults (`Settings::union_inputs` says the same).
    let inputs = fleetd_tasks::settings::Settings::union_inputs(global);
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || {
        let settings = fleetd_bones::clock::note_spent("task_settings", || fleetd_tasks::settings::Settings::load(&root))?;
        fleetd_bones::clock::note_spent("task_rows", || fold.task_rows(&settings))
    });
    let said = fleetd_bones::bnw::mount(bones, rows, inputs, landtell::bones(chat_dir, state_root)).map_err(|e| format!("duty 5 bnw: {e}"))?;
    fleetd_bones::heal::mount(bones, landtell::bones(chat_dir, state_root), escalation(global), heal_door(global)).map_err(|e| format!("duty 5 heal: {e}"))?;
    fleetd_bones::loops::mount_pulse(bones, Some(said)).map_err(|e| format!("duty 5 pulse: {e}"))?;
    let (place, git) = threads_git(global, stands);
    let (lane_fold, lane_values) = (Arc::clone(tasks), fleetd_tasks::resident::values(global));
    // The rows' own settings, read once here: Settings::load in the look would refuse every look on a root with a
    // second claims book, and this reader only wants the rows' lanes.
    let row_lanes: fleetd_bones::threads::LanesFn = Arc::new(move || {
        let st = fleetd_tasks::settings::Settings::from_values(&lane_values)?;
        let rows = lane_fold.task_rows(&st)?;
        Ok(rows.values().flat_map(|row| fleetd_tasks::commitproof::row_lanes(row.as_ref())).map(|lane| format!("lane/{lane}")).collect())
    });
    fleetd_bones::threads::mount(bones, Some(landtell::bones(chat_dir, state_root)), place, git, Some(row_lanes))
        .map_err(|e| format!("duty 5 threads: {e}"))
}

/// The handoff door as the lead's tick opens it: one ready row to a seat with room, over the front's own roster.
fn row_hand(tasks: &Arc<fleetd_tasks::Tasks>, state_root: &Path, global: &Path) -> fleetd_planner::rowmove::Hand {
    let (tasks, state_root, global) = (Arc::clone(tasks), state_root.to_path_buf(), global.to_path_buf());
    let roster: std::sync::OnceLock<auth::Identities> = std::sync::OnceLock::new();
    Arc::new(move |row: &serde_json::Value, to: &str, because: &str| {
        let roster = roster.get_or_init(|| auth::Identities::at(&state_root, &global));
        let (fleet_home, _) = fleetd_gates::land::duty::homes(&global);
        let measured = fleetd_gates::escalation::measured_repo(&fleet_home, phase::own_release_root().as_deref());
        fleetd_tasks::handoff::hand_on(&tasks, roster, measured.as_deref(), row, to, because)
    })
}

/// The lead's hourly row's trunk read, through fleetd-gates' bounded git (`keeper_lag.git_timeout_s`): for the plan
/// project the checkout `escalation::measured_repo` resolves (`land.meter.repo`, else `keeper_lag.repo`, else this
/// release's home repository) at origin/main; for another project its own registered checkout at its main. Each is
/// resolved when the tick reads. No checkout is an error the row names as unread, never a trunk where every cited path
/// is absent.
fn planlead_trunk(global: &Path) -> fleetd_planner::planlead::Trunk {
    let global = global.to_path_buf();
    Arc::new(move |project: Option<&str>, paths: &[String]| {
        let (repo, trunk_ref) = match project {
            None => {
                let (fleet_home, _) = fleetd_gates::land::duty::homes(&global);
                let repo = fleetd_gates::escalation::measured_repo(&fleet_home, phase::own_release_root().as_deref())
                    .ok_or("no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository)")?;
                (repo, "refs/remotes/origin/main".to_owned())
            }
            Some(name) => {
                let found = fleetd_gates::projects::all(&global)?.into_iter().find(|p| p.name == name)
                    .ok_or_else(|| format!("no checkout of {name} is registered"))?;
                let trunk = found.trunk_ref().map_err(|e| format!("{name}: {e}"))?;
                (found.checkout, trunk)
            }
        };
        let settings = crate::settings::Settings::read(&global).map_or_else(|_| crate::settings::Settings::defaults(), |(s, _)| s);
        let bound = std::time::Duration::from_secs(settings.keeper_lag_git_timeout_s);
        let git = |args: &[&str]| -> Result<String, String> {
            // The tree the trunk names, never a refs/replace rewriting of it (as the threads reader reads it).
            let ran = fleetd_gates::land::git::run(&repo, args, bound, &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_NO_REPLACE_OBJECTS", "1")]);
            if ran.ok() { Ok(ran.out) } else { Err(format!("git {} in {}: {}", args.first().unwrap_or(&""), repo.display(), ran.said(200))) }
        };
        fleetd_planner::planlead::read_trunk(&git, &trunk_ref, paths)
    })
}

fn threads_git(global: &Path, stands: &fleetd_gates::watch::stand::Held) -> (Option<fleetd_bones::threads::WhereFn>, Option<fleetd_bones::threads::GitFn>) {
    let (fleet_home, _) = fleetd_gates::land::duty::homes(global);
    let tree = phase::own_release_root();
    let Some(repo) = fleetd_gates::escalation::measured_repo(&fleet_home, tree.as_deref()) else {
        return (None, None);
    };
    // The front's settings, read through its catalog as every other front setting is, for the git bound
    // `keeper_lag.git_timeout_s` (default 60, 5..600): a malformed value was refused by name at start, never silently
    // defaulted; unread settings keep the shipped default.
    let settings = crate::settings::Settings::read(global).map_or_else(|_| crate::settings::Settings::defaults(), |(s, _)| s);
    let trunk_ref = "refs/remotes/origin/main".to_owned();
    let stands = Arc::clone(stands);
    let registered = global.to_path_buf();
    let place: fleetd_bones::threads::WhereFn = Arc::new(move || {
        let flaked = fleetd_bones::clock::hold(&stands).flaked();
        // A registry that does not read leaves the other projects' flake rows open: nothing is closed on it.
        let beside = fleetd_gates::projects::all(&registered).unwrap_or_default().into_iter().filter(|p| p.lands).map(|p| p.checkout).collect();
        Ok(fleetd_bones::threads::Place { repo: repo.clone(), trunk_ref: trunk_ref.clone(), flaked, beside })
    });
    // Bounded by the catalog's own min and max (settings.rs SPECS), so both git readers run one bound.
    let timeout_s = settings.keeper_lag_git_timeout_s;
    let git: fleetd_bones::threads::GitFn = Arc::new(move |repo: &Path, args: &[&str]| {
        let ran = fleetd_gates::land::git::run(
            repo,
            args,
            std::time::Duration::from_secs(timeout_s),
            // The history the refs name, never a refs/replace rewriting of it: the checkout keeps replace refs
            // (a graft's stand-in), and git honors them silently, so an excluded trunk would read as a lane's parent.
            &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_NO_REPLACE_OBJECTS", "1")],
        );
        if ran.ok() { Ok(ran.out) } else { Err(format!("git {}: {}", args.join(" "), ran.said(200))) }
    });
    (Some(place), Some(git))
}

type LightLaneRow = (String, Option<Vec<serde_json::Value>>, Option<String>);

/// Per-seat lane census over an already-read seat name list (shared by `light_lane_census`, `lane-spawn` and duty 2's wall door, so each reads the seat register once per tick instead of twice).
fn lane_rows_for_names(
    root: &Path,
    running: &std::sync::OnceLock<fleetd_planner::RunningReader>,
    names: &[&str],
    now: f64,
    full: bool,
) -> Result<Vec<LightLaneRow>, String> {
    let knobs = fleetd_tasks::lane_census::Knobs::of(&fleetd_tasks::resident::values_arc(root))?;
    let planner = fleetd_planner::settings::Settings::load(root)?;
    let dir = planner.path(root, "planner.slots_dir");
    let memo_s = planner.number("stopguard.slots_memo_s").unwrap_or(300.0);
    let max = planner.number("planner.slots_memo_max_bytes").unwrap_or(65536.0).max(1.0) as u64;
    let verdicts = |payload: &serde_json::Value, at: f64| match running.get() {
        Some(read) => read(payload, at),
        None => Err("duty 10's census is not bound yet".to_owned()),
    };
    Ok(names
        .iter()
        .map(|&seat| {
            let memo = fleetd_planner::reading::memo_path(&dir, seat);
            match fleetd_tasks::lane_census::session_from_memo(&memo, seat, now, memo_s, max) {
                Ok(session) => {
                    let (rows, why) = fleetd_tasks::lane_census::seat_rows(session.as_ref(), seat, now, &knobs, full, &verdicts);
                    (seat.to_owned(), Some(rows), why)
                }
                Err(why) => (seat.to_owned(), None, Some(why)),
            }
        })
        .collect())
}

fn wall_seat_lane_rows(
    root: &Path,
    running: &std::sync::OnceLock<fleetd_planner::RunningReader>,
    seat: &str,
) -> (Vec<serde_json::Value>, Option<String>) {
    let now = fleetd_tasks::clock::now();
    match lane_rows_for_names(root, running, &[seat], now, true) {
        Ok(rows) => rows
            .into_iter()
            .next()
            .map(|(_, rows, why)| (rows.unwrap_or_default(), why))
            .unwrap_or((Vec::new(), Some("the lane census named no row for this seat".to_owned()))),
        Err(why) => (Vec::new(), Some(why)),
    }
}

fn light_lane_census(
    global: &Path,
    seats: Arc<fleetd_seats::SeatsDuty>,
    running: Arc<std::sync::OnceLock<fleetd_planner::RunningReader>>,
) -> fleetd_bones::waits::Lanes {
    let root = global.to_path_buf();
    Arc::new(move |scope, now| {
        let records = seats.records()?;
        let names: Vec<&str> = match scope {
            Some(seat) if !records.contains_key(seat) => {
                return Ok(vec![(seat.to_owned(), None, Some("no registered live session for this seat".into()))]);
            }
            Some(seat) => vec![seat],
            None => records.keys().map(String::as_str).collect(),
        };
        lane_rows_for_names(&root, &running, &names, now, false)
    })
}

fn full_lane_grader(
    global: &Path,
    running: Arc<std::sync::OnceLock<fleetd_planner::RunningReader>>,
) -> fleetd_tasks::laneboard::LaneGrader {
    let root = global.to_path_buf();
    Arc::new(move |seat: &str, payload: &serde_json::Value| {
        let unread = |why: String| (Vec::new(), Some(why));
        let knobs = match fleetd_tasks::lane_census::Knobs::of(&fleetd_tasks::resident::values(&root)) {
            Ok(k) => k,
            Err(why) => return unread(format!("settings unread ({why})")),
        };
        let verdicts = |p: &serde_json::Value, at: f64| match running.get() {
            Some(read) => read(p, at),
            None => Err("duty 10's census is not bound yet".to_owned()),
        };
        let now = fleetd_tasks::clock::now();
        let (rows, why) = fleetd_tasks::lane_census::seat_rows(Some(payload), seat, now, &knobs, true, &verdicts);
        // `seat_rows` answers plain objects; the board's rows are their maps (an array element that is not an object
        // reads as an empty row rather than dropping a lane silently).
        let rows: Vec<fleetd_tasks::record::Row> = rows
            .into_iter()
            .map(|r| r.as_object().cloned().unwrap_or_default())
            .collect();
        (rows, why)
    })
}

fn idle_seat_scopes(
    global: &Path,
    seats: &Arc<fleetd_seats::SeatsDuty>,
    planner: &Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>>,
) -> fleetd_tasks::resident::idleseat::SeatScopes {
    use fleetd_tasks::resident::idleseat::{SeatScope, MODE_UNREAD};
    let (root, register, planner) = (global.to_path_buf(), Arc::clone(seats), Arc::clone(planner));
    Arc::new(move |names: &[String], now: f64| {
        // Unreadable, no seat is in it: each one's mode says so below.
        let records = register.records().unwrap_or_default();
        let held = planner.get().map(|p| p.resident().held());
        let settings = held.as_ref().and_then(|h| h.inputs.settings.as_ref().ok());
        let modes = fleetd_planner::resident::modes_sample_for_tick(held.as_deref(), &root, now)
            .ok()
            .map(|(modes, _)| modes);
        names
            .iter()
            .map(|seat| {
                let word = |k: &str| {
                    records
                        .get(seat)
                        .and_then(|r| r.get(k))
                        .and_then(serde_json::Value::as_str)
                        .filter(|w| !w.is_empty())
                        .map(str::to_owned)
                };
                let family = word("family");
                let unread = family.is_some() || !records.contains_key(seat);
                let mut scope = SeatScope { mode: unread.then(|| MODE_UNREAD.to_owned()), pool: family.clone(), family };
                if let (Some(family), Some(s), Some(modes)) = (&scope.family, settings, &modes) {
                    let read = fleetd_planner::modes::seat_mode(modes, family, word("project").as_deref(), seat, s);
                    scope.pool = Some(fleetd_planner::modes::family_word(family, s));
                    scope.mode = read.map(|(mode, _)| mode);
                }
                (seat.clone(), scope)
            })
            .collect()
    })
}

/// Duty 8's resident jobs on duty 5's clock (fleetd_tasks::resident), over the readers this composition binds: the task union (as the BNW watch reads it, woken by its ledgers and route index), and duty 9's machine post for each wake.
#[allow(clippy::too_many_arguments)]
/// native-only: the paths the clock watches
fn duty8_resident(
    bones: &Arc<fleetd_bones::Bones>,
    tasks: &Arc<fleetd_tasks::Tasks>,
    promise_sample: readiness::Sample,
    owner_notifier: Arc<dyn fleetd_tasks::owner::OwnerNotifier>,
    seats: &Arc<fleetd_seats::SeatsDuty>,
    global: &Path,
    state_root: &Path,
    chat: &fleetd_chat::ChatDuty,
    setting: &residentpasses::Setting,
    light_census: fleetd_bones::waits::Lanes,
    lane_running: Arc<std::sync::OnceLock<fleetd_planner::RunningReader>>,
    lanefill_planner: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>>,
    planner_cell: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>>,
    stack_cell: Arc<std::sync::OnceLock<fleetd_bones::stack_pass::look::Held>>,
    carried_claude_rows: Option<fleetd_seats::atrest::ClaudeHelperRows>,
    width_half: Option<fleetd_tasks::resident::idleseat::Half>,
) -> Result<(fleetd_bones::outbound::LastRows, fleetd_tasks::resident::lanefill::Read), String> {
    let chat_dir = chat.store().chat_dir.as_path();
    // Read through the resident's settings reader so an override that does not decode leaves the defaults.
    let task_settings = fleetd_tasks::settings::Settings::from_values(&fleetd_tasks::resident::values(global));
    // The union's own files, from the same read (`Settings::union_inputs` says the same).
    let inputs = fleetd_tasks::settings::Settings::union_inputs(global);
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || {
        let settings = fleetd_bones::clock::note_spent("task_settings", || fleetd_tasks::settings::Settings::load(&root))?;
        fleetd_bones::clock::note_spent("task_rows", || fold.task_rows(&settings))
    });
    let census: fleetd_tasks::resident::laneend::LaneRead = Arc::new(move || {
        let now = fleetd_infra::time::now_epoch();
        Ok(light_census(None, now)?.into_iter().map(|(seat, rows, why)| {
            (seat, match why { Some(why) => Err(why), None => Ok(rows.unwrap_or_default()) })
        }).collect())
    });
    let tell = landtell::bones(chat_dir, state_root);
    fleetd_tasks::resident::laneend::mount(bones, Arc::clone(&census), Arc::clone(&rows), Arc::clone(&tell), inputs)
        .map_err(|e| format!("duty 8 lane-end: {e}"))?;
    let spawn_seats = Arc::clone(seats);
    let spawn_root = global.to_path_buf();
    let spawn_running = Arc::clone(&lane_running);
    let spawn_snapshot: fleetd_tasks::resident::lanespawn::LaneSnapshot = Arc::new(move || {
        let records = spawn_seats.records().map_err(|why| format!("the seat register did not read ({why})"))?;
        let now = fleetd_infra::time::now_epoch();
        let names: Vec<&str> = records.keys().map(String::as_str).collect();
        let rows = lane_rows_for_names(&spawn_root, &spawn_running, &names, now, false)
            .map_err(|why| format!("the lane census did not read ({why})"))?;
        let seats = rows
            .into_iter()
            .map(|(seat, rows, why)| (seat, match why { Some(why) => Err(why), None => Ok(rows.unwrap_or_default()) }))
            .collect();
        let projects = records
            .into_iter()
            .filter_map(|(seat, rec)| {
                let project = rec.get("project").and_then(serde_json::Value::as_str).filter(|p| !p.is_empty())?.to_owned();
                Some((seat, project))
            })
            .collect();
        Ok((seats, projects))
    });
    fleetd_tasks::resident::lanespawn::mount_snapshot(bones, spawn_snapshot, global).map_err(|e| format!("duty 8 lane-spawn: {e}"))?;
    let register = Arc::clone(seats);
    let facts: fleetd_tasks::resident::idleseat::Seats = Arc::new(move || {
        let records = register.records_and_verdicts()?;
        Ok(records
            .into_iter()
            .map(|(seat, (rec, state))| {
                let word = |k: &str| rec.get(k).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                let facts = fleetd_tasks::resident::idleseat::SeatFacts { state, project: word("project"), role: word("role") };
                (seat, facts)
            })
            .collect())
    });
    let headroom: fleetd_tasks::resident::idleseat::Headroom = {
        let root = global.to_path_buf();
        Arc::new(move || {
            let now = fleetd_infra::time::now_epoch();
            fleetd_planner::reading::headroom_at(&root, now)
        })
    };
    let rows_assigned = Arc::clone(&rows);
    let (rows_clock, facts_clock, headroom_clock) = (Arc::clone(&rows), Arc::clone(&facts), Arc::clone(&headroom));
    let rows_owner_wait = Arc::clone(&rows);
    let rows_notwhole = Arc::clone(&rows);
    let rows_standdown = Arc::clone(&rows);
    let rows_liveseen = Arc::clone(&rows);
    let (rows_after, rows_freed) = (Arc::clone(&rows), Arc::clone(&rows));
    let (lead_seats, lead_setting) = (Arc::clone(seats), setting.clone());
    let lead: fleetd_tasks::resident::Lead = Arc::new(move |seat: &str| {
        let record = lead_seats.records()?.remove(seat).unwrap_or_default();
        Ok(lead_seats.lead_for(&record, &|key| lead_setting.found(key)))
    });
    let blocker_acks = fleetd_tasks::resident::idleseat::BlockerAcks::from_store(chat.store().clone());
    let idle_scopes = idle_seat_scopes(global, seats, &planner_cell);
    fleetd_tasks::resident::idleseat::mount_with_lead(
        bones,
        facts,
        rows,
        headroom,
        Arc::clone(&tell),
        width_half,
        None,
        Some(blocker_acks),
        Some(idle_scopes),
        Some(Arc::clone(&lead)),
    )
    .map_err(|e| format!("duty 8 idle-seat: {e}"))?;
    {
        let seat_duty = Arc::clone(seats);
        let seat_facts: fleetd_tasks::resident::lanecap::Seats = Arc::new(move || {
            let records = seat_duty.records()?;
            Ok(records
                .into_iter()
                .map(|(name, rec)| {
                    let family = rec.get("family").and_then(serde_json::Value::as_str).map(str::to_owned);
                    let role = rec.get("role").and_then(serde_json::Value::as_str).map(str::to_owned);
                    (name, fleetd_tasks::resident::lanecap::SeatFacts { family, role })
                })
                .collect())
        });
        let verdict_duty = Arc::clone(seats);
        let verdicts: fleetd_tasks::resident::lanecap::Verdicts = Arc::new(move |names: &[String]| verdict_duty.verdicts(names));
        let modes_root = global.to_path_buf();
        let modes_cell = Arc::clone(&planner_cell);
        let modes: fleetd_tasks::resident::lanecap::Modes = Arc::new(move |now| {
            let held = modes_cell.get().map(|planner| planner.resident().held());
            let sample = fleetd_planner::resident::modes_sample_for_tick(held.as_deref(), &modes_root, now);
            promise_sample.record(now, sample.as_ref().ok().and_then(|(modes, live)| live.map(|until| (modes, until))));
            let (got, _) = sample.map_err(|_| "the capacity modes did not read".to_string())?;
            Ok(got.into_iter().map(|(key, m)| (key, m.mode, m.lanes)).collect())
        });
        let ask: fleetd_tasks::resident::offer::AskPattern = Arc::new(|| Some(fleetd_tasks::resident::offer::ASK_PATTERN_DEFAULT.to_owned()));
        let waiting_cell = Arc::clone(&planner_cell);
        let waiting: fleetd_tasks::resident::lanecap::Waiting = Arc::new(move |now| waiting_cell.get().and_then(|planner| planner.waiting(now)));
        fleetd_tasks::resident::lanecap::mount(bones, global, seat_facts, verdicts, fleetd_planner::reading::lane_places(global), modes, ask, waiting).map_err(|e| format!("duty 8 lane-capacity: {e}"))?;
    }
    let assigned = fleetd_tasks::resident::idleassigned::Binds {
        seats: Arc::clone(seats),
        rows: rows_assigned,
        chat: fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global),
        freeze_dir: fleetd_seats::facts::FREEZE_RECORD_DIR.to_owned(),
        root: global.to_path_buf(),
    };
    fleetd_tasks::resident::idleassigned::mount(bones, global, assigned).map_err(|e| format!("duty 8 idle-assigned: {e}"))?;
    let follow_ledger = task_settings
        .as_ref()
        .map_or_else(|_| global.join("follow.jsonl"), |st| global.join(&st.ledger_file));
    fleetd_tasks::resident::goalround::mount(bones, Arc::clone(tasks)).map_err(|e| format!("duty 8 goal rounds: {e}"))?;
    let register = Arc::clone(seats);
    let names_setting = setting.clone();
    let names: fleetd_tasks::resident::lanefill::Names = Arc::new(move |families: &[String]| {
        let records = register.records()?;
        let headless = names_setting.found(LANEFILL_HEADLESS_SEATS);
        Ok(records.into_iter().filter(|(seat, rec)| {
            let word = |k: &str| rec.get(k).and_then(serde_json::Value::as_str).unwrap_or_default().to_lowercase();
            words_seat_on(headless.clone(), seat)
                || register.guest_sessions(seat).is_some()
                || (fleetd_seats::recipe::turn_source(&word("harness")) == fleetd_seats::recipe::TURN_DRIVER
                    && families.iter().any(|pat| fleetd_infra::glob::fnmatch_case(&word("family"), pat)))
        }).map(|(seat, _)| seat).collect())
    });
    let read = lane_fill_read(global.to_path_buf(), lanefill_planner, Arc::clone(tasks), setting.clone());
    let (hold_root, hold_planner) = (global.to_path_buf(), Arc::clone(&planner_cell));
    let hold: fleetd_tasks::resident::lanefill::Hold = Arc::new(move |seat: &str, now: f64| {
        lanefill_hold(&hold_root, seat, now, stack_cell.get(), hold_planner.get().map(Arc::as_ref))
    });
    let (launch_seats, alive_seats, launch_tasks) = (Arc::clone(seats), Arc::clone(seats), Arc::clone(tasks));
    let helper_rows_census = Arc::new(
        carried_claude_rows
            .or_else(|| seats.helper_census().map(|h| Arc::clone(&h.claude_rows)))
            .unwrap_or_else(|| fleetd_planner::census::helper_door_reader(global)),
    );
    let (launch_root, launch_state_root, launch_planner, launch_running, launch_setting, launch_census) = (global.to_path_buf(), state_root.to_path_buf(), Arc::clone(&planner_cell), Arc::clone(&lane_running), setting.clone(), Arc::clone(&helper_rows_census));
    let door_b_wake_state = Arc::new(std::sync::Mutex::new(fleetd_planner::doorb::WakeState::default()));
    let launch_wake_state = Arc::clone(&door_b_wake_state);
    // As for seatlive::Clock, a slow reader can lose a sample but cannot hold up a start.
    // One worker and at most one pending snapshot; dropping the launch binding closes the channel.
    let (shadow_tx, shadow_rx) = std::sync::mpsc::sync_channel::<fleetd_planner::doorb::StartSample>(1);
    let _ = std::thread::Builder::new().name("fleetd-door-b-shadow".into()).spawn(move || {
        for sample in shadow_rx {
            fleetd_infra::dutyio::fold("fleetd-door-b-shadow", || sample.record());
        }
    });
    let (second_root, second_state, second_seats, second_planner, second_setting) = (global.to_path_buf(), state_root.to_path_buf(), Arc::clone(seats), Arc::clone(&planner_cell), setting.clone());
    let second_tasks = Arc::clone(tasks);
    let start_second: secondtry::Start = Arc::new(move |seat: &str, row: &str, now: f64| {
        secondtry::wants_work(row, second_tasks.row_strict(row))?;
        if !secondtry::by_turn(row) {
            return Err("one try, by turns".to_owned());
        }
        let planner = second_planner.get().ok_or("its budget did not read (duty 10's planner is not bound yet)")?;
        let held = planner.resident().held();
        let s = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
        let family = fleetd_seats::keycheck::recorded_family(&second_root, &second_state, seat).ok().flatten();
        let card = secondtry::place_for_seat(s, family.as_deref(), seat, &fleetd_planner::doorb::fetch_engine_http)?;
        let target = secondtry::target(borrowed_helper_target(&second_root, second_tasks.as_ref(), second_seats.as_ref(), seat, row)?);
        let start = || fleetd_seats::duty::launch_headless_helper(second_seats.as_ref(), seat, row, Some(secondtry::NOTE), Some(&target));
        launch_second_try_on_login(&second_root, seat, row, now, start_bound_s(&second_setting), planner, &held, start).map(|_| card)
    });
    let asked_setting = setting.clone();
    secondtry::mount(bones, global, Arc::new(move |seat: &str| words_seat_on(asked_setting.found(secondtry::SETTING), seat)), Arc::clone(&start_second))?;
    let first_second = start_second;
    let launch: fleetd_tasks::resident::lanefill::Launch = Arc::new(move |seat: &str, row: &str, note: Option<&str>| {
        let planner = launch_planner.get().ok_or("its budget did not read (duty 10's planner is not bound yet)")?;
        let now = fleetd_infra::time::now_epoch();
        let lift_s = fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S;
        let live_row_rec = match launch_tasks.row_strict(row) {
            Ok(Some(rec)) => {
                if fleetd_tasks::record::closed(&rec) {
                    return Err(format!(
                        "{row} is closed ({}){}",
                        fleetd_tasks::record::s(&rec, "state"),
                        fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING,
                    ));
                }
                if let Some(hold) = fleetd_tasks::actuator::row_hold_or_drop(&rec, now, lift_s) {
                    return Err(format!(
                        "{row} is marked {} by {}: {}{}",
                        hold.kind,
                        hold.by,
                        hold.why,
                        fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING,
                    ));
                }
                Some(serde_json::Value::Object(rec))
            }
            Ok(None) | Err(_) => None,
        };
        // A reading helper has no row: its place and its project stand in for one at the door.
        let reading = row.strip_prefix(fleetd_seats::duty::READING_ROW)
            .map(|project| reading_target(&launch_root, launch_tasks.as_ref(), launch_seats.as_ref(), seat, project))
            .transpose()?;
        let live_row_rec = live_row_rec.or_else(|| reading.as_ref().map(|(_, at)| at.clone()));
        let seat_family = fleetd_seats::keycheck::recorded_family(&launch_root, &launch_state_root, seat).ok().flatten();
        let brief_vals = fleetd_tasks::resident::values_arc(&launch_root);
        let tier_words = fleetd_tasks::brief::tier_brief_words(&brief_vals);
        let grace_h = fleetd_tasks::brief::grace_hours(&brief_vals);
        let brief_policy = fleetd_tasks::brief::policy_for_family(seat_family.as_deref(), &tier_words);
        let brief_check = live_row_rec.as_ref().and_then(|v| v.as_object()).and_then(|rec| {
            let is_task = rec.get("kind").and_then(serde_json::Value::as_str).is_none_or(|k| k.is_empty() || k == "task");
            (is_task && brief_policy == fleetd_tasks::brief::Policy::Brief)
                .then(|| fleetd_tasks::brief::gate_row(&launch_root, rec, seat_family.as_deref(), &tier_words, grace_h, now))
        });
        if let Some((check, fleetd_tasks::brief::GateVerdict::Stop { missing, .. })) = &brief_check {
            return Err(format!(
                "{row} needs a brief before fleet starts it on {seat} (missing: {}){}{}",
                missing.join(", "),
                check.self_brief_note(),
                fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING,
            ));
        }
        let running_cb = launch_running.get();
        let row_owner = live_row_rec
            .as_ref()
            .and_then(|v| v.get("owner"))
            .and_then(serde_json::Value::as_str);
        let active = fleetd_tasks::resident::lanefill::active_helper_owners_for_row_in(
            &launch_root,
            &launch_state_root,
            seat,
            row_owner,
            now,
            running_cb.map(|r| r.as_ref() as &fleetd_tasks::lane_census::Running<'_>),
            Some(launch_census.as_ref()),
        )?;
        if let Some(who) = active.get(row) {
            return Err(format!(
                "{row} is already worked by {who}{}",
                fleetd_tasks::resident::lanefill::ROW_ALREADY_WORKED_NOT_STARTING,
            ));
        }
        let ttl = start_bound_s(&launch_setting);
        let free = || {
            let lanes = seat_lanes(&launch_root, seat, now, planner, &planner.resident().held(), true).map_err(|(_, why)| why)?;
            lanes.free.map(|free| (free, lanes.taken)).ok_or_else(|| "it has no numbered budget".to_owned())
        };
        let target = match &reading {
            Some((target, _)) => target.clone(),
            None => borrowed_helper_target(&launch_root, launch_tasks.as_ref(), launch_seats.as_ref(), seat, row)?,
        };
        let lent = live_row_rec.as_ref().and_then(|r| r.get("lent"));
        if let Some(project) = target.as_ref().filter(|_| reading.is_none()).and_then(|t| t.project.as_deref()).filter(|p| !fleetd_planner::lend::handed(lent, p, seat)) {
            let held = planner.resident().held();
            let s = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
            let rules = fleetd_planner::lend::parse_rules(&launch_root, s);
            let view = launch_tasks.task_rows(&fleetd_tasks::settings::Settings::load(&launch_root)?)?;
            let loan = loan_now(&launch_root, &launch_state_root, &held, &rules, s, view.as_ref(), project, seat_family.as_deref(), now,
                running_cb.map(|r| r.as_ref() as &fleetd_tasks::lane_census::Running<'_>), Some(launch_census.as_ref()))?;
            if let Some((family, limit, on)) = loan.filter(|(_, limit, on)| on.len() >= *limit) {
                return Err(format!("{row} stays: loan full, {project} {family} {} of {limit}{}", on.len(),
                    fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING));
            }
        }
        let shape_note = reading
            .is_none()
            .then(|| live_row_rec.as_ref().and_then(serde_json::Value::as_object))
            .flatten()
            .and_then(|rec| launch_tasks.same_shape_line(rec, 3));
        let merged_note = match (note.map(str::trim).filter(|n| !n.is_empty()), shape_note) {
            (Some(a), Some(b)) => Some(format!("{a} {b}")),
            (Some(a), None) => Some(a.to_owned()),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let handle = launch_with_door_b(
            &launch_root,
            seat,
            row,
            now,
            ttl,
            planner,
            live_row_rec.as_ref(),
            Some(&launch_wake_state),
            &shadow_tx,
            free,
            || fleetd_seats::duty::launch_headless_helper(launch_seats.as_ref(), seat, row, merged_note.as_deref(), target.as_ref()),
        )?;
        let twice = note.is_none() && reading.is_none() && target.is_none() && words_seat_on(launch_setting.found(secondtry::SETTING), seat);
        if twice && live_row_rec.as_ref().and_then(serde_json::Value::as_object).is_some_and(secondtry::fits) {
            secondtry::record(&launch_root, seat, row, now, secondtry::HURTS, &first_second(seat, row, now));
        }
        if let Some((check, _)) = &brief_check {
            let proj = live_row_rec
                .as_ref()
                .and_then(|v| v.as_object())
                .and_then(fleetd_tasks::verbs::tagged_project)
                .unwrap_or("");
            let row_landed = live_row_rec
                .as_ref()
                .and_then(|v| v.as_object())
                .is_some_and(|rec| fleetd_tasks::finished::trunk_commit(rec).is_some());
            let owes_brief = reading.is_none() && !row_landed;
            let _ = fleetd_tasks::brief::record_code_start(
                &launch_root,
                now,
                seat,
                seat_family.as_deref().unwrap_or(""),
                proj,
                row,
                check,
                owes_brief,
            );
        }
        if let Err(why) = launch_tasks.begun_after(row, now) {
            eprintln!("lane-fill: {row} was started and its start stamp did not write: {why}");
        }
        // The seat's free-lanes memo counts it now, whether or not its harness ever sends a hook event.
        let payload = serde_json::Map::from_iter([("_fleet_helper".to_owned(), serde_json::json!(row))]);
        planner.note(fleetd_planner::seatlive::Note { seat: seat.to_owned(), event: "SessionStart".into(), payload, harness: None, refused: None });
        Ok(handle)
    });
    let alive: fleetd_tasks::resident::lanefill::Alive = Arc::new(move |handle: &str| {
        fleetd_seats::duty::headless_helper_alive(alive_seats.as_ref(), handle)
    });
    // What an ended helper left: its commits, and its jobs from fab's own list, newest first, a page at a time.
    let (worked_seats, worked_tasks, worked_root) = (Arc::clone(seats), Arc::clone(tasks), global.to_path_buf());
    let worked: fleetd_tasks::resident::lanefill::Worked = Arc::new(move |seat: &str, row: &str, since: f64| {
        let repo = borrowed_helper_repo(&worked_root, worked_tasks.as_ref(), worked_seats.as_ref(), seat, row)?;
        fleetd_seats::duty::helper_worked(worked_seats.as_ref(), seat, row, since, repo.as_deref(), &|repo: &Path, before: Option<i64>| {
            let before = before.map(|rid| rid.to_string());
            let mut words = vec!["job", "list", "--limit", "200"];
            words.extend(before.iter().flat_map(|rid| ["--before", rid.as_str()]));
            let raw = fleetd_gates::watch::fab_cli(repo, &words).ok_or("fab job list did not answer")?;
            serde_json::from_str(&raw).map_err(|e| format!("fab job list is no list of jobs: {e}"))
        })
    });
    let (brought_seats, brought_tasks, brought_root) = (Arc::clone(seats), Arc::clone(tasks), global.to_path_buf());
    let brought: fleetd_tasks::resident::lanefill::Brought = Arc::new(move |seat: &str, row: &str, since: f64| {
        let repo = borrowed_helper_repo(&brought_root, brought_tasks.as_ref(), brought_seats.as_ref(), seat, row)?;
        let trunk_of = |at: &Path| fleetd_tasks::resident::lanefill::trunk_name(at, Some(&brought_root));
        fleetd_seats::duty::helper_brought(brought_seats.as_ref(), seat, row, since, repo.as_deref(), &trunk_of)
    });
    let (helper_rows_global, helper_rows_state) = (global.to_path_buf(), state_root.to_path_buf());
    let helpers_census = Arc::clone(&helper_rows_census);
    let helpers: fleetd_tasks::resident::lanefill::Helpers = Arc::new(move |seat: &str| {
        fleetd_tasks::resident::lanefill::seat_living_helper_rows(
            &helper_rows_global,
            &helper_rows_state,
            seat,
            fleetd_infra::time::now_epoch(),
            Some(helpers_census.as_ref()),
        )
    });
    let (active_root, active_state_root, active_running, active_census) = (global.to_path_buf(), state_root.to_path_buf(), Arc::clone(&lane_running), Arc::clone(&helper_rows_census));
    let active_helpers: fleetd_tasks::resident::lanefill::HelperOwners = Arc::new(move |seat: &str| {
        let now = fleetd_infra::time::now_epoch();
        let running_cb = active_running.get();
        fleetd_tasks::resident::lanefill::active_helper_owners_for_seat_with_census(
            &active_root,
            &active_state_root,
            seat,
            now,
            running_cb.map(|r| r.as_ref() as &fleetd_tasks::lane_census::Running<'_>),
            Some(active_census.as_ref()),
        )
    });
    let lane_tip_global = global.to_path_buf();
    let lane_state: fleetd_tasks::resident::lanefill::LaneState = Arc::new(move |repo: &str, lane: &str| {
        fleetd_tasks::resident::lanefill::lane_tip(repo, lane, Some(lane_tip_global.as_path()))
    });
    // `fleet plan` names what lane-fill would start from the same sample.
    let lane_fill = Arc::clone(&read);
    // Item (e): wire Door B's waking half into ONE real place over lane-fill's startable rows.
    // Off/Shadow fall straight through to legacy lane-fill (ZERO real nudges from Door B); On emits ONE batched wake per owner.
    let (wake_root, wake_planner, wake_tasks, wake_tell, wake_state) = (
        global.to_path_buf(),
        Arc::clone(&planner_cell),
        Arc::clone(tasks),
        landtell::bones(chat_dir, state_root),
        Arc::clone(&door_b_wake_state),
    );
    let door_b_waker: fleetd_tasks::resident::lanefill::Waker = Arc::new(move |seat: &str, rows: &[String], _cap: Option<i64>| {
        let Some(planner) = wake_planner.get() else {
            return Ok(("off".to_owned(), "planner unbound".to_owned()));
        };
        let held = planner.resident().held();
        let Ok(s) = held.inputs.settings.as_ref() else {
            return Ok(("off".to_owned(), "settings unread".to_owned()));
        };
        let mode = held.inputs.door_mode(seat);
        if mode != fleetd_planner::doorb::Mode::On {
            // Shadow sends no wakes. Do not take the wake lock or reread every task for a discarded plan.
            return Ok((mode.as_str().to_owned(), format!("door_b {}", mode.as_str())));
        }
        let now = fleetd_infra::time::now_epoch();
        let family = held.inputs.family_of(seat).ok().unwrap_or_default();
        let seat_rec = held.inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|e| e.record.as_ref());
        let free_places = seat_lanes(&wake_root, seat, now, planner, &held, false)
            .ok()
            .and_then(|l| l.free)
            .ok_or_else(|| "door_b free places unknown".to_owned())?;
        let mut wake_rows = Vec::with_capacity(rows.len());
        for id in rows {
            let value = wake_tasks.row_strict(id).ok().flatten().map(serde_json::Value::Object);
            let Ok(walls) = fleetd_planner::doorb::build_live_walls(seat, &family, seat_rec, value.as_ref(), s) else { continue };
            if fleetd_planner::doorb::check_walls(&walls.as_ref()).is_err() { continue; }
            let rec = value.as_ref().and_then(serde_json::Value::as_object);
            let prio = rec
                .as_ref()
                .and_then(|r| r.get("priority").and_then(serde_json::Value::as_str))
                .map(|p| match p {
                    "P0" => 0,
                    "P1" => 1,
                    "P2" => 2,
                    _ => 3,
                })
                .unwrap_or(2);
            let ts = rec.as_ref().and_then(|r| r.get("ts").and_then(serde_json::Value::as_f64)).unwrap_or(now);
            let rev = rec.as_ref().and_then(|r| r.get("rev").and_then(serde_json::Value::as_str)).unwrap_or("0").to_owned();
            let project = rec.as_ref().and_then(|r| r.get("project").and_then(serde_json::Value::as_str)).map(str::to_owned);
            let required_role = rec.as_ref().and_then(|r| r.get("required_role").and_then(serde_json::Value::as_str)).map(str::to_owned);
            wake_rows.push(fleetd_planner::doorb::WakeRow {
                id: id.clone(),
                rev,
                owner: seat.to_owned(),
                project,
                priority: prio,
                ready_at: ts,
                required_role,
                private: walls.row_private,
            });
        }
        let mut rooms = std::collections::BTreeMap::new();
        rooms.insert(
            seat.to_owned(),
            fleetd_planner::doorb::OwnerRoom {
                seat: seat.to_owned(),
                family: family.clone(),
                project: seat_rec.and_then(|r| r.get("project").and_then(serde_json::Value::as_str)).map(str::to_owned),
                homed_project: None,
                role: seat_rec.and_then(|r| r.get("role").and_then(serde_json::Value::as_str)).map(str::to_owned),
                pool_trainable: seat_rec.is_none_or(fleetd_planner::doorb::may_train),
                resting_or_draining: false,
                free_places,
                card_room: None,
            },
        );
        let running = std::collections::BTreeMap::new();
        let mut st = wake_state.lock().unwrap_or_else(|e| e.into_inner());
        let report = fleetd_planner::doorb::dispatch_wakes(
            fleetd_planner::doorb::Mode::On,
            &wake_rows,
            &rooms,
            &running,
            &mut st,
            |batch| {
                let key = format!("doorb-wake:{}:{}:{}", batch.owner, (now as i64), batch.rows.join(","));
                wake_tell(&batch.owner, &batch.line, &key)
            },
        )?;
        if report.sent.is_empty() {
            Ok(("skipped".to_owned(), "door_b no eligible startable rows".to_owned()))
        } else {
            Ok(("sent".to_owned(), format!("door_b batched {} row(s)", report.sent[0].rows.len())))
        }
    });
    let passed_over = {
        let tasks = Arc::clone(tasks);
        Some(Arc::new(move |id: &str| tasks.row(id)) as fleetd_tasks::resident::lanefill::PassedOver)
    };
    let (owed_seats, owed_setting) = (Arc::clone(seats), setting.clone());
    let (owed_home, _) = fleetd_gates::land::duty::homes(global);
    let owed: fleetd_tasks::resident::lanefill::ReadingOwed = Arc::new(move |seat: &str| {
        let words = |key: &str| -> Vec<String> {
            owed_setting.value(key).as_array().into_iter().flatten().filter_map(|w| Some(w.as_str()?.trim().to_owned())).collect()
        };
        let records = owed_seats.records()?;
        let record = records.get(seat);
        let may_borrow = record.is_some_and(|rec| fleetd_seats::record::chats_to_training_why_map(rec).is_none());
        reading_owed(&owed_home, &words("land.next.on"), &words("land.next.projects"), &words("lanefill.unread_readers"), seat,
            checkout_of(record, seat)?, may_borrow, (fleetd_infra::time::now_epoch() * 1000.0) as u64)
    });
    let fill = fleetd_tasks::resident::lanefill::Binds { owed: Some(owed), names, read, waker: Some(door_b_waker), tell: lane_fill_tell(global, chat_dir, state_root), lead, launch: Some(launch), alive: Some(alive), hold: Some(hold), worked: Some(worked), brought: Some(brought), helpers: Some(helpers), active_helpers: Some(active_helpers), lane_state: Some(lane_state), passed_over, freed: Some(rows_freed) };
    fleetd_tasks::resident::lanefill::mount(bones, global, fill).map_err(|e| format!("duty 8 lane-fill: {e}"))?;
    let retry_configured = Arc::clone(&owner_notifier);
    let retry_push = Arc::clone(&owner_notifier);
    fleetd_tasks::resident::pushretry::mount(
        bones,
        global,
        state_root,
        Box::new(move || retry_configured.unreachable_note().is_none()),
        Box::new(move |body: &str, title: &str, _kind: &str, _source: &str, reference: Option<&str>| {
            let card_id = reference.unwrap_or("");
            retry_push.push_card(body, title, card_id)
        }),
    )?;
    let door = task_settings
        .as_ref()
        .map_or_else(|_| global.join("places.jsonl"), |st| global.join(&st.places_ledger_file));
    fleetd_tasks::resident::placebook::mount(bones, door).map_err(|e| format!("duty 8 places: {e}"))?;
    fleetd_tasks::resident::follows::mount(bones, follow_ledger).map_err(|e| format!("duty 8 follow tail: {e}"))?;
    let seats_for_asks = Arc::clone(seats);
    let ask_seats: fleetd_tasks::resident::asks::SeatNames = Arc::new(move || {
        Ok(seats_for_asks.records()?.into_iter().filter_map(|(k, v)| v.get("error").is_none().then_some(k)).collect())
    });
    let (fleet_home, _) = fleetd_gates::land::duty::homes(global);
    let measured = fleetd_gates::escalation::measured_repo(&fleet_home, phase::own_release_root().as_deref());
    let tell = landtell::bones(chat_dir, state_root);
    fleetd_tasks::resident::saiddone::mount(bones, global, Arc::clone(&tell))
        .map_err(|e| format!("duty 8 said-done: {e}"))?;
    let asks = fleetd_tasks::resident::asks::mount(
        bones,
        fleetd_tasks::resident::asks::Binds {
            chat_dir: chat_dir.to_path_buf(),
            repo: measured.clone(),
            seats: Some(ask_seats),
            tell,
            first_commit_min: None,
        },
    )
    .map_err(|e| format!("duty 8 asks: {e}"))?;
    let lead_tasks = Arc::clone(tasks);
    fleetd_tasks::resident::rowclock::mount(
        bones,
        fleetd_tasks::resident::rowclock::Binds {
            rows: rows_clock,
            repo: measured,
            lead: Arc::new(move |project: &str| lead_tasks.lead_now(project)),
            seats: facts_clock,
            headroom: headroom_clock,
            tell: landtell::bones(chat_dir, state_root),
            knobs: None,
        },
    )
    .map_err(|e| format!("duty 8 row-first-commit: {e}"))?;
    // An owner-ask row waiting on the owner's own move that goes late tells its project's lead once (On You's "waiting on
    // you"): the same rows and lead lookup the first-commit clock reads, the same keyed delivery.
    let (owner_rows, owner_lead, owner_answers) = (rows_owner_wait, Arc::clone(tasks), Arc::clone(tasks));
    fleetd_tasks::resident::ownerwait::mount(
        bones,
        fleetd_tasks::resident::ownerwait::Binds {
            rows: owner_rows,
            answered: Arc::new(move |row| fleetd_tasks::owner::answered(&owner_answers, row)),
            lead: Arc::new(move |project: &str| owner_lead.lead_now(project)),
            tell: landtell::bones(chat_dir, state_root),
        },
    )
    .map_err(|e| format!("duty 8 owner-wait: {e}"))?;
    fleetd_tasks::resident::notwhole::mount(
        bones,
        fleetd_tasks::resident::notwhole::Binds {
            rows: rows_notwhole,
            tell: landtell::bones(chat_dir, state_root),
            close: landtell::notwhole_close(chat_dir, state_root, global),
            global: global.to_path_buf(),
        },
    )
    .map_err(|e| format!("duty 8 not-whole: {e}"))?;
    let hold_lead = Arc::clone(tasks);
    fleetd_tasks::resident::standdownwatch::mount(
        bones,
        fleetd_tasks::resident::standdownwatch::Binds {
            rows: rows_standdown,
            lead: Arc::new(move |project: &str| hold_lead.lead_now(project)),
            tell: landtell::bones(chat_dir, state_root),
        },
    )
    .map_err(|e| format!("duty 8 standdown-watch: {e}"))?;
    let look_questions = {
        let bones = Arc::downgrade(&Arc::clone(bones));
        Some(Arc::new(move |name: &str| match bones.upgrade() {
            Some(bones) => {
                let answer = bones.cli(&["q".to_owned(), name.to_owned()]);
                Ok(fleetd_tasks::resident::lookrun::Ran { rc: answer.rc, out: answer.lines.join("\n"), err: answer.notes.join("\n") })
            }
            None => Err("the kernel this question was asked of is gone".to_owned()),
        }) as fleetd_tasks::resident::lookrun::QuestionReader)
    };
    fleetd_tasks::resident::liveseen::mount(
        bones,
        global,
        fleetd_tasks::resident::liveseen::Binds {
            rows: rows_liveseen,
            tell: landtell::bones(chat_dir, state_root),
            question: look_questions,
            close: landtell::liveseen_close(chat_dir, state_root, global),
        },
    )
    .map_err(|e| format!("duty 8 liveseen: {e}"))?;
    let (freeing, ending) = (Arc::clone(tasks), Arc::clone(tasks));
    tasks.wake_on_lift(bones.poster());
    fleetd_tasks::resident::after::mount(
        bones,
        global,
        fleetd_tasks::resident::after::Binds {
            rows: rows_after,
            free: Arc::new(move |id: &str, rev: u64, now: f64, undone: Option<&str>| freeing.free_after(id, rev, now, undone)),
            end_block: Arc::new(move |id: &str, rev: u64, text: &str, now: f64| ending.end_block(id, rev, text, now)),
            tell: landtell::bones(chat_dir, state_root),
            state_root: Some(state_root.to_path_buf()),
        },
    )
    .map_err(|e| format!("duty 8 after-free: {e}"))?;
    tasks.with_asks_reader(asks.reader());
    Ok((asks.last_rows(), lane_fill))
}

fn slot_budget_reader(planner: &Arc<fleetd_planner::Planner>) -> fleetd_tasks::SlotBudgetReader {
    use fleetd_planner::capacity::Limit;
    let planner = Arc::downgrade(planner);
    Arc::new(move |seat| {
        let planner = planner.upgrade().ok_or("the planner duty has stopped")?;
        let cap = planner.resident().held().inputs.limit(seat)
            .map_err(|e| format!("its lane budget did not read ({}: {})", e.kind, e.text))?;
        match cap.limit {
            Limit::Lanes(n) => Ok(n),
            Limit::Uncapped => Err(format!("{seat} is uncapped ({}): it has no numbered slots; {seat}/self is its own context", cap.source)),
            Limit::Unknown => Err(format!("its lane budget did not read ({})", cap.source)),
        }
    })
}

/// The seats' and the planner's word of one seat, for the door's pick of a reader
/// ([fleetd_gates::land::stand::hand_seat_reads]). Modes and settings are read at the first seat asked about, once for the pass.
pub fn seat_reads(home: &Path) -> fleetd_gates::land::stand::SeatReader<'static> {
    let root = home.join("_global");
    let read = std::sync::OnceLock::new();
    Box::new(move |seat, family, record| {
        let now = fleetd_infra::time::now_epoch();
        let held = record.and_then(serde_json::Value::as_object).is_some_and(|r| fleetd_seats::gather::engine_held(r, now).is_some());
        let answers_only = matches!(fleetd_seats::wake::read::rest_record(&root, seat),
            fleetd_seats::wake::Reader::Read(rec) if fleetd_seats::wake::rest::answers_only(&rec));
        let modes = read.get_or_init(|| {
            // fail-open-allow: modes or settings that do not read leave every meter unread, which only orders the pick
            let modes = fleetd_planner::resident::modes_sample_for_tick(None, &root, now).ok()?.0;
            Some((modes, fleetd_planner::settings::Settings::load(&root).ok()?))
        });
        let project = record.and_then(|r| r.get("project")).and_then(serde_json::Value::as_str);
        let mode = modes.as_ref().and_then(|(modes, s)| fleetd_planner::modes::seat_mode(modes, family, project, seat, s)).map(|(mode, _)| mode);
        let elsewhere = fleetd_seats::duty::is_guest(&root, seat);
        fleetd_gates::land::stand::SeatNow { held, answers_only, mode, elsewhere }
    })
}

/// What `seat`, whose checkout this is, is owed to read at `now_ms`: of each project of `on` that lands by the engine
/// (`rows`, its land.next.projects words), the first-rank changes its family may read and nobody else has in hand,
/// counted from the record the landing keeps (no git walk). Its own project's come first. Another project's are its to
/// read only where that project's `readers` is not the team alone and `may_borrow` (law 10: chats that train take no
/// other project). Only a family named in `readers` is owed anything.
#[allow(clippy::too_many_arguments)]
fn reading_owed(
    fleet_home: &Path,
    on: &[String],
    rows: &[String],
    readers: &[String],
    seat: &str,
    checkout: &Path,
    may_borrow: bool,
    now_ms: u64,
) -> Result<Vec<fleetd_tasks::resident::lanefill::Owed>, String> {
    #[derive(serde::Deserialize)]
    struct Reads {
        unread: Option<fleetd_land::unread::Settings>,
    }
    #[derive(serde::Deserialize)]
    struct Lands {
        url: String,
        #[serde(default)]
        readers: fleetd_land::kinds::Readers,
    }
    if readers.is_empty() {
        return Err("lanefill.unread_readers names no family".into());
    }
    let origin = fleetd_infra::routeread::project_identity(checkout);
    let (mut owed, mut mine, mut why) = (Vec::new(), 0, Vec::new());
    for project in on {
        let Some((_, row)) = rows.iter().filter_map(|row| row.split_once('=')).find(|(name, _)| name.trim() == project) else { continue };
        let lands: Lands = serde_json::from_str(row).map_err(|e| format!("land.next.projects {project}: {e}"))?;
        let own = origin.eq_ignore_ascii_case(&fleetd_infra::routeread::normalize_remote(&lands.url));
        if !own && (lands.readers != fleetd_land::kinds::Readers::Fleet || !may_borrow) {
            continue;
        }
        let path = fleet_home.join(fleetd_land::desk::DIR).join(format!("{project}.json"));
        let text = match fleetd_infra::fs::read_regular(&path) {
            Ok(text) => text,
            // A project with no landing of its own here has nothing to count.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let Reads { unread } = serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let Some(s) = unread else { continue };
        let Some(family) = s.family(seat) else {
            why.push(format!("the family of {seat} is not named in unread.families of {project}"));
            continue;
        };
        let Some(place) = readers.iter().position(|r| r == family) else {
            why.push(format!("lanefill.unread_readers does not name {family}"));
            continue;
        };
        let count = fleetd_land::unread_book::kept(&s, &fleetd_land::desk::log_of(fleet_home, project), now_ms).map_err(|e| e.0)?;
        let free = |c: &&fleetd_land::unread::Change| c.held.as_ref().is_none_or(|(by, _)| by == seat);
        let changes: Vec<String> = count.unread.iter()
            .filter(|c| c.rank == 0 && s.family(&c.seat) != Some(family)).filter(free)
            .map(|c| c.id.as_str().to_owned()).collect();
        let due = fleetd_tasks::resident::lanefill::Owed { project: project.clone(), changes, hold_s: s.hold_ms as f64 / 1000.0, place };
        owed.insert(if own { mine } else { owed.len() }, due);
        mine += usize::from(own);
    }
    match why.first() {
        Some(why) if owed.is_empty() => Err(why.clone()),
        _ => Ok(owed),
    }
}

/// The seat record's checkout: its worktree, else its directory.
fn checkout_of<'a>(record: Option<&'a serde_json::Map<String, serde_json::Value>>, seat: &str) -> Result<&'a Path, String> {
    record.and_then(|rec| ["worktree", "directory"].iter().find_map(|k| rec.get(*k)?.as_str().filter(|p| !p.is_empty())))
        .map(Path::new)
        .ok_or_else(|| format!("{seat}'s record names no checkout"))
}

/// Where the helper that reads `project` for `seat` runs, and the project the door's walls hold it to: the seat's own
/// checkout where that is the project's, else the project's registered one, its lead landing what the helper mends.
fn reading_target(
    global: &Path,
    tasks: &fleetd_tasks::Tasks,
    seats: &fleetd_seats::duty::SeatsDuty,
    seat: &str,
    project: &str,
) -> Result<(Option<fleetd_seats::duty::HelperTarget>, serde_json::Value), String> {
    let records = seats.records()?;
    let record = records.get(seat);
    let repo = fleetd_seats::duty::project_repo_from_global(global, project)?
        .ok_or_else(|| format!("project {project} has no registered repository checkout"))?;
    let own = fleetd_infra::routeread::project_identity(&repo) == fleetd_infra::routeread::project_identity(checkout_of(record, seat)?);
    if own {
        let at = record.and_then(|rec| rec.get("project").cloned()).unwrap_or(serde_json::Value::Null);
        return Ok((None, serde_json::json!({"project": at})));
    }
    let lead = tasks.project_lead(project).unwrap_or_else(|_| format!("the lead of {project}"));
    let target = fleetd_seats::duty::HelperTarget { project: Some(project.to_owned()), lead: Some(lead), repo: Some(repo), ..Default::default() };
    Ok((Some(target), serde_json::json!({"project": project})))
}

fn lane_fill_tell(global: &Path, chat_dir: &Path, state_root: &Path) -> fleetd_bones::bnw::Tell {
    let plain = landtell::bones(chat_dir, state_root);
    let (global, chat, state) = (global.to_path_buf(), chat_dir.to_path_buf(), state_root.to_path_buf());
    Arc::new(move |to: &str, text: &str, key: &str| {
        if !text.contains(fleetd_chat::beaconpass::READY_ON) || !fleetd_seats::guest::read_on_our_key(&global, to)? {
            return plain(to, text, key);
        }
        let wants = format!("{}{key}", fleetd_chat::tags::PAGE_WANTS);
        let page = fleetd_chat::tags::render("ask", &[("id", key.to_owned()), ("of", to.to_owned()), ("wants", wants)], Some(text));
        landtell::release_page(&chat, &state, to, &page, key)
    })
}

/// The setting naming seats that allow lanefill Start (a headless helper), `<seat>=on|off` words; off by default.
const LANEFILL_HEADLESS_SEATS: &str = "lanefill.headless_seats";

/// Lane-fill's reading of one seat, as its passes, `fleet plan` and the row mover take it.
fn lane_fill_read(
    lf_root: PathBuf,
    lanefill_planner: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>>,
    lf_tasks: Arc<fleetd_tasks::Tasks>,
    lf_setting: residentpasses::Setting,
) -> fleetd_tasks::resident::lanefill::Read {
    Arc::new(move |seat: &str, now: f64| {
        let ask_re = regex_lite::Regex::new(fleetd_tasks::resident::offer::ASK_PATTERN_DEFAULT).ok();
        let headless = words_seat_on(lf_setting.found(LANEFILL_HEADLESS_SEATS), seat);
        const LANEFILL_HEADLESS_PER_LOOK: u64 = 4;
        let per_look = if headless { LANEFILL_HEADLESS_PER_LOOK } else { 1 };
        /// Maximum queued rows named in one lane-fill message.
        const LANEFILL_ROWS_NAMED: usize = 8;
        let mut doc = lanefill_read_seat(&lf_root, seat, now, &lanefill_planner, &lf_tasks, ask_re.as_ref(),
            LANEFILL_ROWS_NAMED, per_look > 1);
        doc["headless_helpers"] = serde_json::json!(headless);
        doc["far"] = serde_json::json!(fleetd_seats::guest::is_guest(&lf_root, seat)
            .then(|| fleetd_seats::guest::node(&lf_root, seat).unwrap_or_default()));
        const LANEFILL_HEADLESS_FAIL_STOP: u64 = 3;
        doc["headless_per_look"] = serde_json::json!(per_look);
        doc["headless_fail_stop"] = serde_json::json!(LANEFILL_HEADLESS_FAIL_STOP);
        doc
    })
}

/// [`lane_fill_read`] for a process that serves nothing: `fleetd row-moves-dry` judges by the reading the mover takes.
pub fn dry_fill(root: &Path) -> fleetd_tasks::resident::lanefill::Read {
    let planner = Arc::new(std::sync::OnceLock::from(Arc::new(fleetd_planner::Planner::new(root))));
    let setting = residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(root)));
    lane_fill_read(root.to_path_buf(), planner, Arc::new(fleetd_tasks::Tasks::open(root)), setting)
}

/// Whether `seat` is named `on` in a `<seat>=on|off` words list (last matching word wins, exact name, any case).
fn words_seat_on(value: Option<serde_json::Value>, seat: &str) -> bool {
    let Some(words) = value.and_then(|v| v.as_array().cloned()) else { return false; };
    let mut on = false;
    for word in words.iter().filter_map(serde_json::Value::as_str) {
        if let Some((name, flag)) = word.split_once('=') {
            if name.trim().eq_ignore_ascii_case(seat.trim()) {
                on = flag.trim().eq_ignore_ascii_case("on");
            }
        }
    }
    on
}

fn seat_rations(global: &Path, planner: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>>) -> fleetd_tasks::SeatRations {
    let root = global.to_path_buf();
    Arc::new(move |seats: &[String]| match planner.get() {
        Some(planner) => {
            let now = fleetd_infra::time::now_epoch();
            fleetd_planner::resident::rations(&planner.resident().held(), &root, now, seats)
        }
        None => seats.iter().map(|seat| (seat.clone(), Err("duty 10's planner is not bound yet".to_owned()))).collect(),
    })
}

/// Why lane-fill may start no helper for `seat` now (when starting more than 1 helper per look), from readings already held: the
/// stack look's hub gauges and duty 10's burn modes. A reading that holds answers over one that did not read. A full land
/// queue holds nothing: the seat is told to start the same rows itself whatever that queue is.
fn lanefill_hold(
    root: &Path,
    seat: &str,
    now: f64,
    stack: Option<&fleetd_bones::stack_pass::look::Held>,
    planner: Option<&fleetd_planner::Planner>,
) -> Result<Option<String>, String> {
    let pressure = stack.ok_or_else(|| "the stack look is not bound yet".to_owned()).and_then(|held| fleetd_bones::clock::hold(held).pressure(now));
    let quota = || {
        let held = planner.ok_or("duty 10's planner is not bound yet")?.resident().held();
        let (modes, _) = fleetd_planner::resident::modes_sample_for_tick(Some(&held), root, now)?;
        fleetd_planner::resident::rationed(&held, &modes, seat).map(|row| row.map(|m| format!("its family is in {} ({})", m.mode, m.why)))
    };
    let mut unread = None;
    for read in [pressure, quota()] {
        match read {
            Ok(None) => {}
            Ok(why) => return Ok(why),
            Err(why) => unread = unread.or(Some(why)),
        }
    }
    unread.map_or(Ok(None), Err)
}

/// The board's hub roof, off what the stack look and the layers look hold: the two numbers `fleet q stack` prints as
/// `task births` and `unplaced LAND jobs`, each with the time of its own look.
fn hub_roof(stack: Option<&fleetd_bones::stack_pass::look::Held>, now: f64) -> fleetd_planner::hubroof::HubRead {
    use fleetd_bones::stack_pass::{look::LookSettings, summarize_fab};
    let unread = |why: &str| Err(why.to_owned());
    let Some(held) = stack else {
        let why = "the stack look is not bound yet";
        return fleetd_planner::hubroof::HubRead { starts: unread(why), starts_bar: LookSettings::defaults().births.per_s_bar, pressure: Err(why.to_owned()), land_wait_s: unread(why) };
    };
    let hub = fleetd_bones::clock::hold(held);
    let bars = hub.settings.as_ref().map_or_else(|| LookSettings::defaults().births, |s| s.births.clone());
    let starts = match &hub.births {
        None => unread("the stack look has not run yet"),
        Some(b) => match &b.rates {
            None => Err(b.why.clone().unwrap_or_else(|| "/proc/stat did not read".to_owned())),
            Some(r) => r.median.filter(|_| r.span >= bars.window_s / 2.0).map(|m| (m, b.at))
                .ok_or_else(|| format!("under {:.0} s of looks yet", bars.window_s / 2.0)),
        },
    };
    let land_wait_s = match &hub.layers.fab {
        None => unread("the layers look has not run yet"),
        Some(t) => match &t.good {
            None => Err(t.why.clone().unwrap_or_else(|| "fabd has not answered yet".to_owned())),
            Some((at, reply)) => summarize_fab(reply).land_placement.map(|l| (if l.queued > 0 { l.oldest_wait_s } else { 0.0 }, *at))
                .ok_or_else(|| "fabd's answer names no landing jobs".to_owned()),
        },
    };
    fleetd_planner::hubroof::HubRead { starts, starts_bar: bars.per_s_bar, pressure: hub.pressure(now), land_wait_s }
}

/// One seat's helpers at a reading, by the one count's names (fleetd-planner seatlive.rs): `alive`, `waiting` of them only for a
/// machine, `helpers` of them started by fleet, and the places they take of `cap` as the spawn door judges them.
struct SeatLanes {
    cap: Option<i64>,
    taken: i64,
    alive: i64,
    waiting: i64,
    helpers: i64,
    at: f64,
    free: Option<i64>,
    /// Why no helper is added while most of them only wait (board.rs `finish_first`).
    finish: Option<String>,
}

/// `seat`'s lanes now, or its cap if that read and why the rest did not: its budget from duty 10's one resolver
/// (`Inputs::spawn_limit`), and its helpers by its published count. A start (`starts`) counts them anew by the spawn door's own
/// census (`Resident::living`), since the published count is older than the starts just let through.
fn seat_lanes(
    root: &Path,
    seat: &str,
    now: f64,
    planner: &fleetd_planner::Planner,
    held: &fleetd_planner::resident::Held,
    starts: bool,
) -> Result<SeatLanes, (Option<i64>, String)> {
    let cap = match held.inputs.door_b_limit(seat) {
        Ok(c) => match c.limit {
            fleetd_planner::capacity::Limit::Lanes(n) => Some(n as i64),
            fleetd_planner::capacity::Limit::Uncapped => None,
            fleetd_planner::capacity::Limit::Unknown => {
                return Err((None, format!("its budget did not read ({})", c.source)));
            }
        },
        Err(raised) => {
            return Err((None, format!("its budget did not read ({}: {})", raised.kind, raised.text)));
        }
    };
    if fleetd_seats::guest::is_guest(root, seat) {
        let cap = cap.map_or(1, |c| c.min(1));
        let taken = i64::from(fleetd_seats::guest::turn_runs(root, seat, now));
        return Ok(SeatLanes { cap: Some(cap), taken, alive: taken, waiting: 0, helpers: 0, at: now, free: Some((cap - taken).max(0)), finish: None });
    }
    let unread = |why: String| (cap, format!("its lanes did not read ({why})"));
    let settings = held.inputs.settings.as_ref().map_err(|why| unread(format!("settings unread: {why}")))?;
    let max = settings.number("planner.slots_memo_max_bytes").unwrap_or(65536.0).max(1.0) as u64;
    let path = fleetd_planner::reading::memo_path(&settings.path(root, "planner.slots_dir"), seat);
    let memo = fleetd_planner::reading::memo_at(&path, max).map_err(|why| unread(format!("its free-slots memo {why}")))?;
    let memo_s = settings.number("stopguard.slots_memo_s").unwrap_or(300.0);
    let (memo, published) = match memo {
        Some(m) if fleetd_tasks::lane_census::memo_fresh(now - m.at, memo_s) && m.name.eq_ignore_ascii_case(seat) => (m.clone(), m.running),
        old => {
            let last = old.and_then(|m| m.last_said(now)).map_or_else(String::new, |last| format!("; {last}"));
            return Err(unread(format!("no fresh free-slots memo for this seat{last}")));
        }
    };
    let (alive, waiting) = if starts {
        planner.resident().living(seat, &memo, now).map_err(unread)?
    } else {
        (published.ok_or_else(|| unread("its published count holds no number".to_owned()))?, memo.waiting.unwrap_or(0))
    };
    let family = held.inputs.family_of(seat).ok();
    let parked_x = fleetd_planner::ceilings::parked_x(settings, Some(seat), family.as_deref());
    Ok(SeatLanes {
        cap,
        taken: fleetd_planner::ceilings::places_taken(cap, alive, Some(waiting), parked_x),
        alive,
        waiting,
        helpers: memo.helpers,
        at: memo.at,
        free: fleetd_planner::ceilings::free_of(cap, Some(alive), Some(waiting), parked_x),
        // A seat whose helpers mostly wait for a machine is not refilled: another helper adds a wait.
        finish: fleetd_planner::board::finish_first(Some(alive), Some(waiting), settings),
    })
}

/// How long a start may take, after which its reservation ends by itself.
fn start_bound_s(_setting: &residentpasses::Setting) -> f64 {
    fleetd_infra::spawnreserve::RESERVATION_TTL_S
}

/// The unique reservation id of fleet's own start of a helper for `(seat, row)` in the spawn door's book.
/// A per-start sequence nonce ensures a late-returning start past `ttl` can never release a newer start's live reservation.
fn start_id(seat: &str, row: &str) -> String {
    static NEXT_START_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = NEXT_START_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("helper-{seat}-{row}-{}-{seq}", std::process::id())
}

/// Whether fleet's start for a row of `seat` still holds its reservation: its helper, already running or not, is counted by
/// that. The book is read once, at the first row asked; one that does not read holds none, so a helper counts twice for that
/// moment and never not at all.
fn starting_rows<'a>(root: &Path, seat: &'a str, ttl: f64) -> impl Fn(&str) -> bool + 'a {
    let (book, held) = (fleetd_hooks::hubcost::trap_root(root), std::cell::OnceCell::new());
    move |row: &str| {
        held.get_or_init(|| fleetd_infra::spawnreserve::takes(&book, ttl, fleetd_infra::time::now_epoch()).unwrap_or_default())
            .iter()
            .any(|take: &fleetd_infra::spawnreserve::Take| {
                take.seat.as_deref() == Some(seat)
                    && take.kind.as_deref() == Some("lane-fill")
                    && take.holds_row(row)
            })
    }
}

/// Start a helper through `start` on a lane taken for it first, in the spawn door's own book (`spawnreserve`): the seat's
/// lanes are read again under its lock, and until the helper runs the door counts the lane as held, so neither the agent's
/// spawns nor fleet's starts can pass the budget by racing the other. The place is given back when `start` returns, started
/// or refused; a front that dies during it leaves the reservation to end after `ttl`.
#[cfg(test)]
fn launch_on_a_taken_lane(
    root: &Path,
    seat: &str,
    row: &str,
    now: f64,
    ttl: f64,
    free: impl FnOnce() -> Result<i64, String>,
    start: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    launch_on_a_taken_lane_observed(root, seat, row, now, ttl, None, |_| free(), start, || ())
}

/// Same atomic reservation as [`launch_on_a_taken_lane`], invoking `on_admitted` immediately after the reservation
/// succeeds (before `start()` runs) so callers can distinguish admission refusal from post-admission launch failure.
#[allow(clippy::too_many_arguments)]
fn launch_on_a_taken_lane_observed(
    root: &Path,
    seat: &str,
    row: &str,
    now: f64,
    ttl: f64,
    login: Option<&fleetd_hooks::spawnreserve::Login>,
    free: impl FnOnce(i64) -> Result<i64, String>,
    start: impl FnOnce() -> Result<String, String>,
    mut on_admitted: impl FnMut(),
) -> Result<String, String> {
    let book = fleetd_hooks::hubcost::trap_root(root);
    let call = serde_json::Map::from_iter([("tool_use_id".to_owned(), serde_json::json!(start_id(seat, row)))]);
    let mut unread = None;
    // A budget of one lane, held unless the seat has one free past the takes in flight (and no live take holds `row`).
    let held = |own| free(own).map_err(|why| unread = Some(why)).ok().map(|free| 1 - free);
    let row_list = [row.to_owned()];
    let take = match fleetd_hooks::spawnreserve::reserve_counted(
        &book,
        1,
        login,
        held,
        &call,
        Some(seat),
        &row_list,
        Some("lane-fill"),
        ttl,
        now,
    )? {
        fleetd_hooks::spawnreserve::ReserveRowResult::Reserved(take) => take,
        fleetd_hooks::spawnreserve::ReserveRowResult::RowBusy { row, holder } => {
            return Err(format!(
                "{row} is already worked by {holder}{}",
                fleetd_tasks::resident::lanefill::ROW_ALREADY_WORKED_NOT_STARTING,
            ));
        }
        fleetd_hooks::spawnreserve::ReserveRowResult::Held | fleetd_hooks::spawnreserve::ReserveRowResult::Full => {
            return Err(unread.unwrap_or_else(|| fleetd_tasks::resident::lanefill::NO_LANE.to_owned()));
        }
    };
    on_admitted();
    let started = start();
    // The helper runs and is counted, or never did; a take that does not release ends by itself after `ttl`.
    let _ = fleetd_hooks::spawnreserve::release(&book, &take.id);
    started
}

/// Reserve and start the second try (`{row}-b`): its place is on the card the gate named, not among the seat's own,
/// so only row exclusion and the shared login cap (when present) constrain it.
#[allow(clippy::too_many_arguments)]
fn launch_second_try_on_login(
    root: &Path,
    seat: &str,
    row: &str,
    now: f64,
    ttl: f64,
    planner: &fleetd_planner::Planner,
    held: &fleetd_planner::resident::Held,
    start: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let login = fleetd_hooks::spawnreserve::Login::of(&serde_json::json!({"login": held.inputs.login_room(seat)}));
    // When the seat shares a login cap, count its live helpers (including try 1) against `cap + spare` (the login's
    // remaining lanes for this seat) instead of fabricating `free = 1`; spare is folded into `free` so `Login::full`
    // checks `taken + own_held + siblings_started >= cap + spare` without imposing the seat's own cap on the card slot.
    let second_login = login.as_ref().map(|l| fleetd_hooks::spawnreserve::Login { spare: 0, siblings: l.siblings.clone() });
    let free = |_| match &login {
        None => Ok(1),
        Some(l) => {
            let lanes = seat_lanes(root, seat, now, planner, held, true).map_err(|(_, why)| why)?;
            let cap = lanes.cap.ok_or_else(|| "it has no numbered budget".to_owned())?;
            Ok(cap.saturating_add(l.spare).saturating_sub(lanes.taken))
        }
    };
    launch_on_a_taken_lane_observed(root, seat, &format!("{row}-b"), now, ttl, second_login.as_ref(), free, start, || ())
}

#[allow(clippy::too_many_arguments)]
fn launch_with_door_b(
    root: &Path,
    seat: &str,
    row: &str,
    now: f64,
    ttl: f64,
    planner: &fleetd_planner::Planner,
    row_rec: Option<&serde_json::Value>,
    wake_state: Option<&std::sync::Mutex<fleetd_planner::doorb::WakeState>>,
    shadow: &std::sync::mpsc::SyncSender<fleetd_planner::doorb::StartSample>,
    free: impl FnOnce() -> Result<(i64, i64), String>,
    start: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let held = planner.resident().held();
    let door_mode = held.inputs.door_mode(seat);
    let login = fleetd_hooks::spawnreserve::Login::of(&serde_json::json!({"login": held.inputs.login_room(seat)}));
    if door_mode == fleetd_planner::doorb::Mode::Off {
        return launch_on_a_taken_lane_observed(root, seat, row, now, ttl, login.as_ref(), |_| free().map(|(n, _)| n), start, || ());
    }
    if door_mode == fleetd_planner::doorb::Mode::Shadow {
        let mut locked_taken = None;
        let mut admitted = false;
        let observed_free = |own_held: i64| {
            let sample = free();
            locked_taken = Some(sample.as_ref().map(|(_, taken)| taken.saturating_add(own_held)).map_err(Clone::clone));
            sample.map(|(n, _)| n)
        };
        let started = launch_on_a_taken_lane_observed(root, seat, row, now, ttl, login.as_ref(), observed_free, start, || admitted = true);
        let _ = shadow.try_send(fleetd_planner::doorb::StartSample {
            root: root.to_owned(), seat: seat.to_owned(), row: Some((row.to_owned(), row_rec.cloned())), now, held,
            taken: locked_taken, started: started.as_ref().map(|_| ()).map_err(Clone::clone), admitted,
        });
        return started;
    }
    let s = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
    let read = fleetd_planner::doorb::read_door(root, seat, now, &held, Some(row_rec), s);
    let book = fleetd_hooks::hubcost::trap_root(root);

    // Mode::On — Law 10 fail-closed BEFORE taking a lane.
    let walls = read.live_walls.transpose()?;
    let take_id = fleetd_planner::doorb::fresh_take_id(seat, row);
    let mut unread = None;
    let outcome = fleetd_planner::doorb::reserve_at_door(
        &book,
        &fleetd_planner::doorb::ReserveRequest { seat, row, take_id: &take_id, ttl, now },
        |own_held, takes| {
            let (taken, room, login_full) = match seat_lanes(root, seat, now, planner, &held, true) {
                Ok(SeatLanes { cap: None, .. }) => {
                    unread = Some("it has no numbered budget".to_owned());
                    (i64::MAX, None, false)
                }
                Ok(SeatLanes { cap: Some(cap), taken, .. }) => {
                    let taken = taken.saturating_add(own_held);
                    let full = login.as_ref().is_some_and(|l| l.full(takes, taken, cap));
                    (taken, read.card_room.clone(), full)
                }
                Err((_, why)) => {
                    unread = Some(why);
                    (i64::MAX, None, false)
                }
            };
            let mut input =
                held.inputs.door_b_input_with_rival(seat, taken, read.prior_size, read.wall_hits, room, now);
            input.walls = walls.as_ref().map(fleetd_planner::doorb::OwnedWallCheck::as_ref);
            input.unsure = read.unsure.clone();
            (input, login_full)
        },
        &read.today,
        s,
    )?;
    let reserved_id = match outcome {
        fleetd_planner::doorb::ReserveOutcome::Admitted { take_id } => {
            if let Some(why) = unread {
                let _ = fleetd_planner::doorb::release_reservation(&book, &take_id);
                return Err(why);
            }
            take_id
        }
        fleetd_planner::doorb::ReserveOutcome::Lost { why } => {
            if let Some(ws) = wake_state {
                ws.lock().unwrap_or_else(|e| e.into_inner()).mark_lost(seat, row);
            }
            return Err(unread.unwrap_or(why));
        }
        fleetd_planner::doorb::ReserveOutcome::Refused { why } => {
            if why.starts_with(&format!("{row} is already worked by")) {
                return Err(format!("{why}{}", fleetd_tasks::resident::lanefill::ROW_ALREADY_WORKED_NOT_STARTING));
            }
            return Err(unread.unwrap_or(why));
        }
    };
    let started = start();
    let _ = fleetd_planner::doorb::release_reservation(&book, &reserved_id);
    started
}

#[allow(clippy::too_many_arguments)]
fn lanefill_read_seat(
    root: &Path,
    seat: &str,
    now: f64,
    planner_lock: &std::sync::OnceLock<Arc<fleetd_planner::Planner>>,
    tasks: &fleetd_tasks::Tasks,
    owner_ask_re: Option<&regex_lite::Regex>,
    rows_named: usize,
    extra_helpers: bool,
) -> serde_json::Value {
    const OPEN: [&str; 6] = ["open", "active", "triage", "todo", "in_progress", "claimed"];
    const HELD_NAMED: usize = 3;
    let sample = |cap: Option<i64>, running: Option<i64>, why: Option<String>| {
        serde_json::json!({
            "seat": seat,
            "cap": cap,
            "running": running,
            "queued": false,
            "rows": [],
            "under": false,
            "why": why,
        })
    };
    let Some(planner) = planner_lock.get() else {
        return sample(None, None, Some("its budget did not read (duty 10's planner is not bound yet)".into()));
    };
    let held = planner.resident().held();
    let SeatLanes { cap, taken: running, alive, waiting, helpers, at, free, finish } = match seat_lanes(root, seat, now, planner, &held, false) {
        Ok(lanes) => lanes,
        Err((cap, why)) => return sample(cap, None, Some(why)),
    };
    let task_st = match fleetd_tasks::settings::Settings::load(root) {
        Ok(st) => st,
        Err(why) => return sample(cap, Some(running), Some(format!("the task fold did not read ({why})"))),
    };
    let view = match tasks.task_rows(&task_st) {
        Ok(v) => v,
        Err(why) => return sample(cap, Some(running), Some(format!("the task fold did not read ({why})"))),
    };
    let mut mine: std::collections::BTreeMap<String, fleetd_tasks::record::Row> = std::collections::BTreeMap::new();
    for (tid, row) in view.iter() {
        if row
            .get("owner")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|o| o.eq_ignore_ascii_case(seat))
        {
            mine.insert(tid.clone(), (**row).clone());
        }
    }
    let lf_values = fleetd_tasks::resident::values_arc(root);
    let offer_rules = fleetd_tasks::resident::offer::Rules::of_values_with_ask(
        &lf_values,
        owner_ask_re.cloned(),
    ).with_global(root);
    let tier_words = fleetd_tasks::brief::tier_brief_words(&lf_values);
    let grace_h = fleetd_tasks::brief::grace_hours(&lf_values);
    let seat_family = held
        .room
        .memos
        .as_ref()
        .ok()
        .and_then(|ms| ms.iter().find(|m| m.name.eq_ignore_ascii_case(seat)).and_then(|m| m.family.as_deref()))
        .or_else(|| {
            held.inputs
                .register
                .as_ref()
                .ok()
                .and_then(|reg| reg.get(seat))
                .and_then(|s| s.family.as_deref().ok())
        });
    let check_brief = fleetd_tasks::brief::policy_for_family(seat_family, &tier_words) == fleetd_tasks::brief::Policy::Brief;
    let mut brief_cache = fleetd_tasks::brief::PassCache::default();
    if check_brief {
        if let Ok(reg) = held.inputs.register.as_ref() {
            brief_cache.seed_families(
                reg.iter().filter_map(|(name, s)| s.family.as_deref().ok().map(|f| (name.as_str(), f))),
            );
        }
        if let Ok(ms) = held.room.memos.as_ref() {
            brief_cache.seed_families(ms.iter().filter_map(|m| m.family.as_deref().map(|f| (m.name.as_str(), f))));
        }
    }
    let seat_hold = offer_rules.seat_hold(seat, now);
    let finished = fleetd_tasks::finished::Finished::of(root, mine.values(), now, std::time::Duration::from_secs(30), None);
    let mut held_out: Vec<(String, String)> = Vec::new();
    let mut brief_held_rows: Vec<(String, &fleetd_tasks::record::Row)> = Vec::new();
    let mut queued: Vec<(String, &fleetd_tasks::record::Row)> = Vec::new();
    let mut finished_n = 0usize;
    for (tid, row) in &mine {
        let status_ok = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|st| OPEN.contains(&st));
        if !status_ok {
            continue;
        }
        if finished.row(row) {
            finished_n += 1;
            continue;
        }
        let non_brief_why = offer_rules.held_why(row, now).or_else(|| offer_rules.not_ready_why(row, now));
        if let Some(why) = non_brief_why {
            held_out.push((tid.clone(), why));
            continue;
        }
        let lift_s = fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S;
        let held_or_waiting = fleetd_tasks::actuator::row_hold_or_drop(row, now, lift_s).is_some()
            || fleetd_tasks::resident::offer::is_waiting(row, now).is_some();
        let owner = row.get("owner").and_then(serde_json::Value::as_str).unwrap_or("");
        let owner_unrecorded = !owner.is_empty()
            && held.inputs.register.as_ref().is_ok_and(|reg| !reg.contains_key(owner));
        if held_or_waiting || owner_unrecorded {
            continue;
        }
        let brief_why = (check_brief && !fleetd_tasks::resident::liveseen::awaits_look(row, now) && row.get("kind").and_then(serde_json::Value::as_str).is_none_or(|k| k.is_empty() || k == "task"))
            .then(|| {
                let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                    root,
                    row,
                    seat_family,
                    &tier_words,
                    grace_h,
                    now,
                    &finished,
                    &mut brief_cache,
                );
                match verdict {
                    fleetd_tasks::brief::GateVerdict::Stop { missing, .. } => {
                        Some(format!("needs a brief (missing: {}){}", missing.join(", "), check.self_brief_note()))
                    }
                    _ => None,
                }
            })
            .flatten();
        if let Some(why) = brief_why {
            held_out.push((tid.clone(), why));
            brief_held_rows.push((tid.clone(), row));
        } else {
            queued.push((tid.clone(), row));
        }
    }
    let brief_held: Vec<serde_json::Value> = if brief_held_rows.is_empty() {
        Vec::new()
    } else {
        let ids: Vec<String> = brief_held_rows.iter().map(|(tid, _)| tid.clone()).collect();
        let makers = tasks.makers(&ids).unwrap_or_default();
        let mut leads: std::collections::BTreeMap<String, Option<String>> = std::collections::BTreeMap::new();
        brief_held_rows
            .iter()
            .map(|(tid, row)| {
                let maker = makers.get(tid).map(String::as_str);
                let maker_family = maker.and_then(|m| brief_cache.family(root, root, m));
                let project_lead = row
                    .get("project")
                    .or_else(|| row.get("about"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .and_then(|p| leads.entry(p.to_owned()).or_insert_with(|| tasks.lead_now(p).ok()).clone());
                let owed = fleetd_tasks::brief::owed_by(maker, project_lead.as_deref(), maker_family.as_deref(), &tier_words, seat);
                serde_json::json!({"id": tid, "owed_by": owed})
            })
            .collect()
    };
    let canon = |raw: &str| -> String {
        let t = raw.trim();
        if t.is_empty() { return String::new(); }
        fleetd_tasks::custodyserve::project_key(root, Some(t)).unwrap_or_else(|| t.to_owned())
    };
    let seat_project = held
        .inputs
        .register
        .as_ref()
        .ok()
        .and_then(|reg| reg.get(seat))
        .and_then(|s| s.project.as_deref())
        .map(canon)
        .filter(|p| !p.is_empty());
    let is_borrowed = |row: &fleetd_tasks::record::Row| -> bool {
        let Some(sp) = seat_project.as_deref() else { return false };
        let rp = row.get("project").and_then(serde_json::Value::as_str).map(canon).unwrap_or_default();
        !rp.is_empty() && rp != sp
    };
    queued.sort_by(|(aid, arow), (bid, brow)| {
        let ab = is_borrowed(arow);
        let bb = is_borrowed(brow);
        let ak = fleetd_tasks::record::rank_key(arow, &task_st.labels);
        let bk = fleetd_tasks::record::rank_key(brow, &task_st.labels);
        ab.cmp(&bb).then_with(|| ak.cmp(&bk)).then_with(|| aid.cmp(bid))
    });
    // Only a row that can start now is handed out, by the capacity board's own count: one it holds (another's claim, a
    // dispatch, a close waiting on the lead) waits on somebody, and a readiness that did not read hands out none.
    let bodies: Vec<serde_json::Value> = queued.iter().map(|(_, row)| serde_json::Value::Object((*row).clone())).collect();
    let (ready, unread): (Vec<String>, _) = match fleetd_planner::board::startable(&held, root, seat, &bodies, &finished, extra_helpers) {
        Ok(mask) => (queued.iter().zip(mask).filter(|(_, ok)| *ok).map(|((tid, _), _)| tid.clone()).collect(), None),
        Err(why) => (Vec::new(), Some(format!("no row is handed out (which rows can start did not read: {why})"))),
    };
    let mut ready = ready;
    let mut left: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    let rules = held.inputs.settings.as_ref().map(|s| (s, fleetd_planner::lend::parse_rules(root, s)));
    if let (Ok((s, rules)), None) = (rules, &unread) {
        if !rules.is_empty() {
            const WIDTH_READY_STATUSES: &[&str] = &["open"];
            let record = held.inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref());
            let mut loans = std::collections::HashMap::new();
            for (tid, row) in &queued {
                let project = row.get("project").and_then(serde_json::Value::as_str).map(canon).unwrap_or_default();
                let why = if !ready.contains(tid) {
                    let waiting = fleetd_tasks::record::work_status(row).is_some_and(|st| WIDTH_READY_STATUSES.contains(&st));
                    let body = serde_json::Value::Object((*row).clone());
                    (waiting && is_borrowed(row))
                        .then(|| fleetd_planner::lend::not_lent_why(root, &body, &project, seat, seat_family, record, &rules, s))
                        .flatten()
                } else if free.unwrap_or_default() <= 0 {
                    Some("no free place".to_owned())
                } else if is_borrowed(row) && !fleetd_planner::lend::handed(row.get("lent"), &project, seat) {
                    let loan = loans.entry(project.clone()).or_insert_with(|| {
                        loan_now(root, &root.join("fleetd-front"), &held, &rules, s, view.as_ref(), &project, seat_family, now, None, None)
                    });
                    match loan {
                        Ok(Some((family, limit, on))) if on.len() >= *limit && !on.contains(tid) => Some(format!("loan full, {project} {family} {} of {limit}", on.len())),
                        Ok(_) => None,
                        Err(why) => Some(format!("loan of {project} did not read: {why}")),
                    }
                } else {
                    None
                };
                if let Some(why) = why {
                    left.entry(why).or_default().push(tid.clone());
                }
            }
            ready.retain(|tid| !left.iter().any(|(why, ids)| why != "no free place" && ids.contains(tid)));
        }
    }
    let left = left_line(&left, rows_named);
    let named = cap.map_or(rows_named, |c| usize::try_from(c - running).unwrap_or(0).max(1));
    let rows: Vec<String> = ready.iter().take(named.min(rows_named)).cloned().collect();
    // Every row that may start, past the ones named: an extra helper takes from it, and the board counts it.
    let startable: Option<Vec<&String>> = unread.is_none()
        .then(|| queued.iter().filter(|(tid, _)| ready.contains(tid)).map(|(tid, _)| tid).collect());
    // Each named row's revision: a row a helper was started on waits until somebody else, or its state, moves it.
    let revs: serde_json::Map<String, serde_json::Value> = queued.iter()
        .filter(|(tid, _)| extra_helpers && (rows.contains(tid) || startable.iter().flatten().any(|s| *s == tid)))
        .filter_map(|(tid, row)| Some((tid.clone(), fleetd_tasks::resident::lanefill::row_rev(seat, row)?.into())))
        .collect();
    let mut sorted_ids: Vec<&str> = queued.iter().map(|(tid, _)| tid.as_str()).collect();
    sorted_ids.sort_unstable();
    let queued_set = fleetd_infra::crypto::sha256_hex(sorted_ids.join("\n").as_bytes())[..16].to_owned();
    let why = (!held_out.is_empty()).then(|| {
        let named = held_out
            .iter()
            .take(HELD_NAMED)
            .map(|(tid, w)| format!("{tid} ({w})"))
            .collect::<Vec<_>>()
            .join("; ");
        let more = if held_out.len() > HELD_NAMED {
            format!("; +{} more", held_out.len() - HELD_NAMED)
        } else {
            String::new()
        };
        format!(
            "{} owned row(s) wait on another party, each with its reason on the row: {named}{more}",
            held_out.len()
        )
    });
    let unread_why = unread.clone();
    let why = why.into_iter().chain(unread).reduce(|a, b| format!("{a}; {b}"));
    let offer_hold = seat_hold.as_ref().map(|(kind, _)| *kind);
    let under = !matches!(offer_hold, Some(fleetd_tasks::resident::offer::SeatHold::Test | fleetd_tasks::resident::offer::SeatHold::Expert))
        && finish.is_none()
        && free.is_some_and(|n| n > 0);
    let held_why = seat_hold.map(|(_, why)| why);
    let why = held_why.into_iter().chain(finish).chain(why).chain(left).reduce(|a, b| format!("{a}; {b}"));
    serde_json::json!({
        "seat": seat,
        "cap": cap,
        "running": running,
        "alive": alive,
        "waiting": waiting,
        "count_at": at,
        "helpers": helpers,
        "queued": !ready.is_empty(),
        "queued_n": ready.len(),
        "finished": finished_n,
        "rows": rows,
        "free": free,
        "startable": startable,
        "startable_unread": unread_why.is_some(),
        "unread": unread_why,
        "revs": revs,
        "queued_set": queued_set,
        "brief_held": brief_held,
        "under": under,
        "why": why,
    })
}

/// "left: IDS (reason); …" over at most `most` rows, and how many more.
fn left_line(left: &std::collections::BTreeMap<String, Vec<String>>, most: usize) -> Option<String> {
    let (mut room, mut said) = (most, Vec::new());
    for (why, ids) in left {
        let named = &ids[..ids.len().min(room)];
        room -= named.len();
        if !named.is_empty() {
            said.push(format!("{} ({why})", named.join(", ")));
        }
    }
    let more = left.values().map(Vec::len).sum::<usize>() - (most - room);
    let more = if more > 0 { format!("; +{more} more") } else { String::new() };
    (!said.is_empty()).then(|| format!("left: {}{more}", said.join("; ")))
}

/// [`fleetd_planner::lend::loan_held`] over the lenders' running and starting helpers, as both the pass and the launch
/// door count it.
#[allow(clippy::too_many_arguments)]
fn loan_now(
    global: &Path,
    state_root: &Path,
    held: &fleetd_planner::resident::Held,
    rules: &[fleetd_planner::lend::LendRule],
    s: &fleetd_planner::settings::Settings,
    view: &fleetd_tasks::union::View,
    project: &str,
    seat_family: Option<&str>,
    now: f64,
    running: Option<&fleetd_tasks::lane_census::Running<'_>>,
    census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<Option<(String, usize, std::collections::BTreeSet<String>)>, String> {
    let Some(seat_family) = seat_family else { return Ok(None) };
    fleetd_planner::lend::loan_held(
        global,
        rules,
        project,
        seat_family,
        view.iter().map(|(id, row)| (id.as_str(), &**row)),
        |lender| held.inputs.register.as_ref().ok().and_then(|r| r.get(lender)).and_then(|x| x.family.as_ref().ok().cloned()),
        |lender| {
            fleetd_tasks::resident::lanefill::active_helper_owners_for_row_in(global, state_root, lender, None, now, running, census)
                .map(|owners| owners.into_keys().collect())
        },
        s,
    )
}

fn borrowed_helper_target(
    global: &Path,
    tasks: &fleetd_tasks::Tasks,
    seats: &fleetd_seats::duty::SeatsDuty,
    seat: &str,
    row_id: &str,
) -> Result<Option<fleetd_seats::duty::HelperTarget>, String> {
    let Some((b_proj, repo, may_land)) = borrowed_helper_project_and_repo(global, tasks, seats, seat, row_id)? else {
        return Ok(None);
    };
    let lead = tasks.project_lead(&b_proj)?;
    Ok(Some(fleetd_seats::duty::HelperTarget { project: Some(b_proj), lead: Some(lead), repo, may_land, ..Default::default() }))
}

/// Resolve the borrowed project's checkout path when `row_id` belongs to a different project than `seat`.
fn borrowed_helper_repo(
    global: &Path,
    tasks: &fleetd_tasks::Tasks,
    seats: &fleetd_seats::duty::SeatsDuty,
    seat: &str,
    row_id: &str,
) -> Result<Option<std::path::PathBuf>, String> {
    Ok(borrowed_helper_project_and_repo(global, tasks, seats, seat, row_id)?.and_then(|(_, repo, _)| repo))
}

fn borrowed_helper_project_and_repo(
    global: &Path,
    tasks: &fleetd_tasks::Tasks,
    seats: &fleetd_seats::duty::SeatsDuty,
    seat: &str,
    row_id: &str,
) -> Result<Option<(String, Option<std::path::PathBuf>, bool)>, String> {
    let task_st = fleetd_tasks::settings::Settings::load(global)?;
    let view = tasks.task_rows(&task_st)?;
    let Some(row) = view.get(row_id) else {
        return Err(format!(
            "{row_id} is not in the task record, so its project is unknown: not started{}",
            fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING,
        ));
    };
    let row_proj_raw = row
        .get("project")
        .and_then(serde_json::Value::as_str)
        .or_else(|| row.get("about").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let Some(row_proj_raw) = row_proj_raw else {
        return Err(format!(
            "{row_id} names no project: not started; its owner sets one{}",
            fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING,
        ));
    };
    let canon = |raw: &str| fleetd_tasks::custodyserve::project_key(global, Some(raw)).unwrap_or_else(|| raw.to_owned());
    let row_proj = canon(row_proj_raw);
    let records = seats.records()?;
    let seat_proj = records
        .get(seat)
        .and_then(|rec| rec.get("project"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(canon);
    if seat_proj.as_deref() == Some(row_proj.as_str()) {
        return Ok(None);
    }
    let repo = fleetd_seats::duty::project_repo_from_global(global, &row_proj)?;
    let may_land = tasks
        .row_strict(row_id)
        .ok()
        .flatten()
        .is_some_and(|full| fleetd_tasks::handoff::row_grants_land(global, &full, &row_proj, seat));
    Ok(Some((row_proj, repo, may_land)))
}

fn escalation_lead(global: &Path) -> Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    escalation_lead_at(fleet_home, fab_home)
}

fn escalation_lead_at(
    fleet_home: std::path::PathBuf,
    fab_home: std::path::PathBuf,
) -> Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync> {
    Arc::new(move || Ok(fleetd_gates::escalation::lead(&fleet_home, &fab_home, phase::own_release_root().as_deref())))
}

fn outbound(
    bones: &fleetd_bones::Bones,
    global: &Path,
    chat_dir: &Path,
    state_root: &Path,
    last_rows: Option<fleetd_bones::outbound::LastRows>,
) -> Result<(), String> {
    use fleetd_bones::clock::Input;
    use fleetd_bones::outbound::Owed;
    use std::sync::Arc;
    let store = Arc::new(fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global));
    let settings = Arc::new(fleetd_chat::settings::Settings::new(global));
    let (s, st) = (Arc::clone(&store), Arc::clone(&settings));
    let owed: Owed = Arc::new(move |seat: &str, aid: &str, target: &str| {
        let view = fleetd_chat::pending::Pending { store: &s, settings: &st };
        view.owed_pair(seat, aid, target)
    });
    // The directories `pending.read_lanes` stats (pending.rs): room files and dms under the chat dir, the cursor,
    // ack, roster and seen state families under `state/` — a write to any re-reads the owed view.
    let state = chat_dir.join(fleetd_chat::store::STATE_SUBDIR);
    let pending_inputs: Vec<Input> = [
        chat_dir.join("dm"),
        state.clone(),
        state.join(fleetd_chat::store::ACK_FAMILY),
        state.join(fleetd_chat::store::CURSOR_FAMILY),
        state.join(fleetd_chat::store::ROSTER_FAMILY),
        state.join("seen"),
        chat_dir.to_path_buf(),
    ]
    .into_iter()
    .map(Input::Dir)
    .collect();
    let handle = fleetd_bones::outbound::mount(
        bones,
        Some(owed),
        landtell::bones(chat_dir, state_root),
        last_rows,
        pending_inputs,
    )
    .map_err(|e| format!("duty 9 outbound: {e}"))?;
    fleetd_chat::pending::bind_send_state(Some(handle.send_reader()));
    Ok(())
}

fn heal_door(global: &Path) -> fleetd_bones::heal::Door {
    let (root, dry_root) = (global.to_path_buf(), global.to_path_buf());
    let entries = move || {
        let now = fleetd_store::time::now();
        let live = fleetd_store::store_model::load_all_rows(&root, None, now).into_iter().filter(|e| {
            matches!(e.status.as_str(), fleetd_store::store_model::STATUS_LIVE | fleetd_store::store_model::STATUS_PROVISIONAL)
                && !fleetd_store::store_model::expired(e, now)
        });
        Some(live.filter_map(|e| Some((e.id.clone(), serde_json::to_value(&e).ok()?))).collect())
    };
    let dry = move |argv: &[String]| fleetd_store::dry_check(&dry_root, argv, fleetd_store::time::now());
    fleetd_bones::heal::Door { entries: Box::new(entries), dry: Box::new(dry) }
}

/// Duty 2's bodies on duty 5's clock (reserve-park, seat-affects, seat-memory, mood obligations), with the
/// seams they act through: the settings catalog, duty 9's delivery, duty 8's task union and duty 2's own relaunch door.
fn seat_bodies(bones: &fleetd_bones::Bones, seats: &Arc<fleetd_seats::SeatsDuty>, tasks: &Arc<fleetd_tasks::Tasks>, global: &Path, state_root: &Path, chat_dir: &Path, lands: fleetd_seats::bodies::Lands) -> Result<(), String> {
    let catalog = fleetd_store::SettingsDuty::new(global);
    let setting: fleetd_seats::bodies::Setting = Arc::new(move |key: &str| {
        catalog.fold().get("fleet").and_then(|p| p.lookup(key, None))
            .map_or(serde_json::Value::Null, |(v, _)| fleetd_store::settings::val::to_serde(&v))
    });
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || {
        let settings = fleetd_bones::clock::note_spent("task_settings", || fleetd_tasks::settings::Settings::load(&root))?;
        fleetd_bones::clock::note_spent("task_rows", || fold.task_rows(&settings))
    });
    let door = Arc::clone(seats);
    let relaunch: fleetd_seats::bodies::Relaunch = Arc::new(move |seat: &str, args: &[String]| door.relaunch_by_kernel(seat, args));
    let seams = fleetd_seats::bodies::Seams { setting, relaunch: Some(relaunch), tell: Some(landtell::bones(chat_dir, state_root)), rows: Some(rows), lands: Some(lands), stood_down: Some(stood_down_reader()) };
    seats.bind_ask_close(landtell::seatdots_close(chat_dir, state_root, global));
    // Duty 10's api-credit verdict for the seats a fallback_of= key names, read as the idle-seat headroom reads it.
    let planner_root = global.to_path_buf();
    let gates: fleetd_seats::reservepark::CreditGates =
        Arc::new(move |seats: &[String], now: f64| fleetd_planner::reading::fallback_gates(&planner_root, seats, now));
    let mood = fleetd_seats::moodsub::MoodDoors {
        comment_row: Some(landtasks::comment_row(global, state_root, Arc::clone(tasks))),
        close_mood_ask: Some(landtell::mood_ask_close(chat_dir, state_root, global)),
        rows_watch: Some(fleetd_tasks::settings::Settings::union_inputs(global)),
    };
    let (ledger, left_root, key_root, push_root) = (Arc::clone(tasks), global.to_path_buf(), global.to_path_buf(), global.to_path_buf());
    let left = fleetd_seats::nothingleft::Doors {
        read: Arc::new(move |now| ledger.left(now, &left_root)),
        project: Arc::new(move |name: &str| fleetd_tasks::health::known(&key_root, name)),
        push: Arc::new(move |title: &str, text: &str, page: &str| fleetd_actuators::notify_cli::owner_push(&push_root, text, title, "milestone", "nothing-left", Some(page))),
    };
    fleetd_seats::bodies::mount(bones, Arc::clone(seats), seams, Some(gates), Some(left), mood)
}

struct CustodyOutboxBody {
    tasks: Arc<fleetd_tasks::Tasks>,
    every: std::time::Duration,
    signin: SigninNotice,
}

type SigninNotice = Box<dyn FnMut() -> Result<(), String> + Send>;

/// A refused GitHub sign-in is said on the same minute's tick: the record the push check keeps becomes the owner's one
/// card and a row in the project's room.
fn signin_notice(tasks: Arc<fleetd_tasks::Tasks>, global: &Path, fab: std::path::PathBuf, state_root: &Path, chat_dir: &Path) -> SigninNotice {
    let (global, state, chat) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
    Box::new(move || {
        let since = fleetd_store::registry_publish::visibility::refused_since(&fab)?;
        fleetd_tasks::owner::signin_notice(&tasks, since, &|text, key| {
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as u64);
            let s = tick::follower_settings_in(&global, Some(fab.clone()), now);
            let room = [&s.project_room, &s.watch.notice_room].into_iter().map(|r| r.trim()).find(|r| !r.is_empty()).unwrap_or("release");
            landtell::bones_room(&chat, &state)(room, text, key)
        })
    })
}

impl fleetd_bones::clock::Body for CustodyOutboxBody {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        ctx.wake_in(self.every);
        if let Err(why) = (self.signin)() {
            // Retried next minute; the custody retry below does not wait for it.
            eprintln!("fleetd: the GitHub sign-in notice: {why}");
        }
        match self.tasks.custody_outbox_tick() {
            Ok(doc) if doc["refill"]["replay"].as_bool() == Some(true) => fleetd_bones::clock::Outcome::Unchanged,
            Ok(_) => fleetd_bones::clock::Outcome::Changed,
            Err(why) => fleetd_bones::clock::Outcome::Failed(why),
        }
    }
}

/// The proxy wall's lead page: the walled seat's lead (`SeatsDuty::lead_for` over its register record, the paging order
/// every seat page takes) told through duty 9's machine tell. A seat with no readable lead is not paged, and says why.
fn wall_page(setting: &residentpasses::Setting, seats: &Arc<fleetd_seats::SeatsDuty>, chat_dir: &Path, state_root: &Path)
             -> fleetd_planner::proxywall::Page {
    let (live, seats, tell) = (setting.clone(), Arc::clone(seats), landtell::bones(chat_dir, state_root));
    Arc::new(move |seat: &str, text: &str, key: &str| {
        let record = seats.records()?.remove(seat).unwrap_or_default();
        let setting = |k: &str| live.found(k);
        let lead = seats.lead_for(&record, &setting).ok_or_else(|| format!("no lead reads for {seat}"))?;
        tell(&lead, text, key)?;
        Ok(lead)
    })
}

fn usage_passes(bones: &fleetd_bones::Bones, global: &Path, seats: &Arc<fleetd_seats::SeatsDuty>, tell: fleetd_bones::bnw::Tell,
                notice: fleetd_planner::NoticePost, owner_push: NotifyPush)
                -> Result<(), String> {
    use fleetd_planner::{orcaread, usageread};
    let host = Arc::clone(seats);
    let rates: orcaread::RateLimits = Arc::new(move |timeout, refresh| {
        host.rate_limits(timeout, refresh).map_err(|e| match e {
            fleetd_seats::host::HostError::Refused { why, .. } | fleetd_seats::host::HostError::Unreadable(why)
            | fleetd_seats::host::HostError::NotFound(why) => why,
        })
    });
    bones
        .mount("timer:pass:longtail-usage", fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(60.0)),
            at_start: false,
            doc: orcaread::PASS_DOC.to_owned(),
            body: Box::new(orcaread::Pass::new(global, rates)),
        })
        .map_err(|e| format!("duty 10 longtail-usage: {e}"))?;
    let host = Arc::clone(seats);
    let kept: usageread::KeptCopies = Arc::new(move |home: &Path| host.kept_copies(home));
    let user_home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(std::path::PathBuf::from);
    let census = Arc::clone(seats);
    let seat_rows: usageread::SeatRows = Arc::new(move || census.live_rows_read());
    bones
        .mount("timer:pass:usage", fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(45.0)),
            at_start: false,
            doc: usageread::PASS_DOC.to_owned(),
            body: Box::new(usageread::Pass::new(global, user_home.as_deref(), kept, Arc::new(usageread::run_bounded), tell)
                .with_seat_rows(seat_rows)
                .with_notice(notice)
                .with_push(Arc::new(move |body, kind, source, title| owner_push(body, kind, source, title).0.rc == 0))),
        })
        .map_err(|e| format!("duty 10 usage: {e}"))
}

fn mount_custody_outbox(bones: &fleetd_bones::Bones, tasks: &Arc<fleetd_tasks::Tasks>, signin: SigninNotice) -> Result<(), String> {
    let every_s = bones
        .settings()
        .raw("bones.poll_s")
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite())
        .map_or(60.0, |v| v.clamp(0.05, fleetd_infra::time::MAX_DURATION_S));
    let every = fleetd_infra::time::safe_duration_secs(every_s);
    bones
        .mount(
            "timer:kernel:tick:custody-outbox",
            fleetd_bones::clock::Mount {
                inputs: Vec::new(),
                due_in: Some(every),
                at_start: false,
                doc: "custody outbox retry, lease expiry, and propose-mode refill over held snapshot".to_owned(),
                body: Box::new(CustodyOutboxBody { tasks: Arc::clone(tasks), every, signin }),
            },
        )
        .map_err(|e| format!("duty 8 custody-outbox: {e}"))
}

const WALL_TURNS_EVERY_S: f64 = 5.0;

/// Deliver a keyed machine DM for `fleetd wallfront` missed-turn lead pages through duty 9.
pub fn wallfront_deliver(chat_dir: &Path, state_root: &Path, to: &str, text: &str, key: &str) -> Result<(), String> { landtell::bones(chat_dir, state_root)(to, text, key) }

fn mount_wall_turns(bones: &fleetd_bones::Bones, seats: &Arc<fleetd_seats::SeatsDuty>, setting: &residentpasses::Setting, chat_dir: &Path, state_root: &Path) -> Result<(), String> {
    struct WallTurns(Arc<fleetd_seats::SeatsDuty>, fleetd_bones::bnw::Tell, residentpasses::Setting);
    impl fleetd_bones::clock::Body for WallTurns {
        fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
            let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let seats = Arc::clone(&self.0);
            let setting = self.2.clone();
            let lead = move |record: &serde_json::Map<String, serde_json::Value>| seats.lead_for(record, &|key| setting.found(key));
            let tell = Arc::clone(&self.1);
            let deliver = move |to: &str, text: &str, key: &str| tell(to, text, key);
            let pager = fleetd_seats::walldoor::Pager { lead: &lead, deliver: &deliver };
            let lines = self.0.wall_turns(now, Some(&pager), None);
            ctx.wake_in(std::time::Duration::from_secs_f64(WALL_TURNS_EVERY_S)); // duration-secs-f64-allow: compile-time constant WALL_TURNS_EVERY_S
            if lines.is_empty() { fleetd_bones::clock::Outcome::Unchanged } else { fleetd_bones::clock::Outcome::Changed }
        }
    }
    let m = fleetd_bones::clock::Mount {
        inputs: Vec::new(),
        due_in: Some(std::time::Duration::from_secs_f64(WALL_TURNS_EVERY_S)), // duration-secs-f64-allow: compile-time constant WALL_TURNS_EVERY_S
        at_start: false,
        doc: "a wall's end types its seat's turn: vendor wall observation into walldoor and prompt watch wake (duty 2 walldoor)".to_owned(),
        body: Box::new(WallTurns(Arc::clone(seats), landtell::bones(chat_dir, state_root), setting.clone())),
    };
    bones.mount("timer:kernel:tick:devin-rate-limit", m).map_err(|e| format!("duty 2 wall-turns: {e}"))
}

fn stood_down_reader() -> fleetd_seats::healthtick::StoodDownFn {
    Arc::new(|rows, now| fleetd_tasks::actuator::stood_down_ids(rows, now, fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S))
}

fn mount_wall_door(bones: &fleetd_bones::Bones, seats: &Arc<fleetd_seats::SeatsDuty>, rows: fleetd_seats::healthtick::RowsFn, global: &Path, setting: &residentpasses::Setting, chat_dir: &Path, state_root: &Path) -> Result<(), String> {
    struct WallDoor {
        seats: Arc<fleetd_seats::SeatsDuty>,
        door: fleetd_seats::walldoor::Door,
        global: std::path::PathBuf,
        landfast: std::path::PathBuf,
        tell: fleetd_bones::bnw::Tell,
        setting: residentpasses::Setting,
    }
    impl fleetd_bones::clock::Body for WallDoor {
        fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
            let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let lanes = |seat: &str| self.seats.lane_rows_at(seat);
            let tickets = fleetd_seats::walldoor::tickets_of(self.landfast.clone());
            let (seats, tell) = (Arc::clone(&self.seats), Arc::clone(&self.tell));
            let setting = self.setting.clone();
            let page = move |seat: &str, text: &str, key: &str| {
                // Without its record the seat's own lead is unknown: the page goes to the next in the paging order, and says so.
                let (record, unread) = match seats.records() {
                    Ok(mut records) => (records.remove(seat).unwrap_or_default(), String::new()),
                    Err(why) => (Default::default(), format!("\n(@{seat}'s own lead is UNKNOWN: {why})")),
                };
                let sent = match seats.lead_for(&record, &|k| setting.found(k)) {
                    Some(lead) => tell(&lead, &format!("{text}{unread}"), key),
                    None => Err("no lead reads".to_owned()),
                };
                if let Err(why) = sent {
                    eprintln!("fleetd: wall door: the page about {seat} reached nobody ({why}): {text}{unread}");
                }
            };
            let stop = |seat: &str, _: &str| self.seats.wall_stop(seat);
            let seams = fleetd_seats::walldoor::Seams { lanes: &lanes, tickets: &tickets, stop: Some(&stop), resume: None, waker: None, quiet: None, tell: &page, hands: None };
            let global = self.global.clone();
            let ended = move |record: &serde_json::Map<String, serde_json::Value>| {
                let session = record.get("session").and_then(serde_json::Value::as_str).unwrap_or("");
                fleetd_seats::health_read::recorded_failure(&global, session, now)
            };
            // The reset of the pool the seat's CLI draws, from the pane host's usage record duty 10's pass keeps.
            let global = self.global.clone();
            let meter = move |cli: &str, window: &str, now: f64| {
                let s = fleetd_planner::settings::Settings::load(&global)?;
                fleetd_planner::orcaread::spent_reset(fleetd_planner::orcaread::load(&global, &s).as_ref(), &s, cli, window, now)
            };
            let lines = self.seats.wall_door_turn(&self.door, &seams, &ended, &meter, now);
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.seats.wall_door_look_s()));
            if lines.is_empty() { fleetd_bones::clock::Outcome::Unchanged } else { fleetd_bones::clock::Outcome::Changed }
        }
    }
    let (_, fab_home) = fleetd_gates::land::duty::homes(global);
    let answers = Arc::clone(seats);
    let pool_root = global.to_path_buf();
    let meters_root = global.to_path_buf();
    let credit_root = global.to_path_buf();
    let setter = landtell::bones(chat_dir, state_root);
    let mut door = fleetd_seats::walldoor::Door::new(global).with_rows(rows, landtell::bones_room(chat_dir, state_root))
            .with_stood_down(stood_down_reader())
            .with_pool(Arc::new(move |account, since, now| fleetd_planner::pools::claude_wall_look(&pool_root, account, since, now)))
            .with_answered(Arc::new(move |seat, since, now| answers.wall_answer(seat, since, now)))
            .with_meters(Arc::new(move |now| fleetd_planner::reading::seat_meters(&meters_root, now)), Arc::new(move |to, text, key| { let _ = setter(to, text, key); }))
            .with_freezer(seats.door_freezer())
            .with_credit(Arc::new(move |now| fleetd_planner::apicredit::empty_seats(&credit_root, now)));
    if let Some(cover_s) = seats.timings.wall_cover_after_s {
        door = door.with_cover_after(cover_s);
    }
    let body = WallDoor {
        seats: Arc::clone(seats),
        door,
        global: global.to_path_buf(),
        landfast: fab_home.join("_global").join(".state").join("landfast"),
        tell: landtell::bones(chat_dir, state_root),
        setting: setting.clone(),
    };
    seats.bind_pane_door(body.door.clone(), body.landfast.clone())?;
    // The one line that continues a seat names its helpers the same limit ended.
    seats.bind_helpers(fleetd_planner::autoswitch::helpers::for_continue(global));
    let m = fleetd_bones::clock::Mount {
        inputs: Vec::new(),
        due_in: Some(fleetd_infra::time::safe_duration_secs(seats.wall_door_look_s())),
        at_start: false,
        doc: "a seat at a wall its error dates is rested until it and resumed after it (duty 2 walldoor)".to_owned(),
        body: Box::new(body),
    };
    bones.mount("timer:kernel:tick:wall-door", m).map_err(|e| format!("duty 2 wall-door: {e}"))
}

fn flips(
    bones: &fleetd_bones::Bones,
    global: &Path,
    keeper: &fleetd_gates::watch::Held,
    resume: Option<fleetd_bones::flips::Resume>,
) -> Result<fleetd_bones::flips::Flips, String> {
    let (k, g) = (std::sync::Arc::clone(keeper), global.to_path_buf());
    let flip: fleetd_bones::flips::FlipNow = std::sync::Arc::new(move || {
        let mut state = fleetd_bones::clock::hold(&k);
        // An unread follower state leaves the hold with no flip, which holds back no remedy and no page; it is said.
        if let Err(why) = state.read_release(&g) {
            eprintln!("fleetd-incidents: release flips unread, so no incident is held for one: {why}");
        }
        state.lands.flip.as_ref().map(|f| fleetd_bones::health_passes::flips::FlipRecord {
            commit: f.commit.clone(),
            at: f.at,
            last: f.last,
            action: f.action.clone().unwrap_or_default(),
        })
    });
    let k2 = std::sync::Arc::clone(keeper);
    let (g, live) = (global.to_path_buf(), bones.live());
    let unread: fleetd_bones::flips::Unread = std::sync::Arc::new(move || {
        let last = fleetd_bones::clock::hold(&k2).lands.flip.as_ref().map(|f| f.last);
        fleetd_bones::flips::journal_unread(&g, &live.now().release_flip_actions, last)
    });
    fleetd_bones::flips::mount(bones, fleetd_bones::flips::Flips { flip, unread, resume })
        .map_err(|e| format!("duty 5 flips: {e}"))
}

/// Duty 5's route rollout count: `timer:kernel:tick:routes` reads `routes.json` at main's
/// newest landed commit and the land `bones.pulse.routes_window_min` before it (one `git show` per commit, cached) and
/// folds `routes.counted` into `fleet q rollout`. `lands` is duty 4's lands fold (`Land::lands.lands`), `show` a bounded
/// `git show <sha>:routes.json` (falling back to `go/kept-client/routes.json`) in the measured checkout.
fn rollout(bones: &fleetd_bones::Bones, keeper: &fleetd_gates::watch::Held) -> Result<(), String> {
    let k = std::sync::Arc::clone(keeper);
    let lands: fleetd_bones::rollout::Lands = std::sync::Arc::new(move || {
        let state = fleetd_bones::clock::hold(&k);
        state.lands.lands.iter().map(|r| (r.at, r.new.clone())).collect()
    });
    let k2 = std::sync::Arc::clone(keeper);
    let show: fleetd_bones::rollout::Show = std::sync::Arc::new(move |sha: &str| {
        let timeout = std::time::Duration::from_secs(fleetd_bones::settings::READ_TIMEOUT_S);
        let repo = fleetd_bones::clock::hold(&k2).where_.as_ref().map(|w| w.repo.clone())
            .ok_or_else(|| "no measured checkout".to_owned())?;
        for rel in ["routes.json", "go/kept-client/routes.json"] {
            let spec = format!("{sha}:{rel}");
            let ran = fleetd_gates::land::git::run(&repo, &["show", &spec], timeout, &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
            if ran.code == 0 {
                return Ok(ran.out);
            }
            if ran.code < 0 {
                return Err("TimeoutExpired".to_owned());
            }
        }
        Err("CalledProcessError".to_owned())
    });
    fleetd_bones::rollout::mount(bones, lands, show).map_err(|e| format!("duty 5 release readiness: {e}"))
}

/// Duty 4's watches on duty 5's clock: what stands still in the landing systems, main's moves, and the land meter's pass
/// over the task rows. The front binds the doors they act through: duty 9's keyed DMs from the `bones` sender, duty 14's
/// owner push (a storm from `land-still`) and the trunk fetch.
fn land_watch(
    bones: &fleetd_bones::Bones,
    global: &Path,
    chat_dir: &Path,
    state_root: &Path,
    land: &Arc<fleetd_gates::land::LandDuty>,
    stands: &fleetd_gates::watch::stand::Held,
) -> Result<fleetd_gates::watch::Held, String> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    let pushed = global.to_path_buf();
    let metered = Arc::clone(land);
    let binds = fleetd_gates::watch::Binds {
        tell: landtell::bones(chat_dir, state_root),
        push: Arc::new(move |text: &str| fleetd_actuators::notify_cli::owner_push(&pushed, text, "the landing stands still", "storm", "land-still", None)),
        seal: Some(landtell::seal(state_root)),
        fetch: Arc::new(fleetd_gates::watch::git_fetch),
        meter: Some(Arc::new(move |repo: &Path, at: f64| metered.meter_pass(repo, at))),
        fleet_home,
        fab_home,
        release_root: phase::own_release_root(),
    };
    let room = landtell::room_post(chat_dir, state_root);
    let land = fleetd_gates::watch::mount(bones, binds.clone(), stands, Some(room)).map_err(|e| format!("duty 4 land watch: {e}"))?;
    // Duty 5's self-healing reads the land ledger and the running code from this checkout.
    bones.bind_measured(fleetd_gates::watch::measured(&land, &binds));
    Ok(land)
}

fn pushes(bones: &fleetd_bones::Bones, global: &Path, tasks: &Arc<fleetd_tasks::Tasks>) -> Result<(), String> {
    use fleetd_bones::land_passes::PUSH_CLOCK_WRITER;
    let record = Arc::clone(tasks);
    let row_acted: fleetd_bones::land_passes::RowActed =
        Arc::new(move |id, since, until| record.acted_between(id, PUSH_CLOCK_WRITER, since, until).ok().flatten());
    let owner_pushes = global.join(".state").join("owner-pushes.jsonl");
    let owner_decisions = global.join("owner-decisions.jsonl");
    fleetd_bones::land_passes::mount_pushes(bones, &owner_pushes, &owner_decisions, row_acted)
        .map_err(|e| format!("duty 5 pushes: {e}"))?;
    let (window_h, _) = fleetd_bones::land_passes::review_windows(bones.settings());
    fleetd_bones::tails::mount_owner(bones, &owner_pushes, &owner_decisions, window_h)
        .map_err(|e| format!("duty 9 owner tails: {e}"))
}

fn resident(bones: &Arc<fleetd_bones::Bones>, global: &Path, state_root: &Path, chat_dir: &Path, setting: &residentpasses::Setting) -> Result<(), String> {
    use fleetd_actuators::resident as d14;
    let live = setting.clone();
    let setting: d14::Setting = Arc::new(move |key: &str| live.value(key));
    // The seat that keeps main: `incidents.board_owners` names it (layer:land), else the keeper of the landing engine's code.
    let keeper: fleetd_actuators::resident::Keeper = {
        let (duties, lead) = (fleetd_bones::holder::Duties::new(global, away(global, chat_dir), keeper(global)), escalation(global));
        Arc::new(move || duties.ask("layer:land", || lead()).map(|asked| asked.seat))
    };
    // The landing engine tries a patch in a warm room, and takes a cure in, by an order this front signs for the red's author.
    let engine = {
        let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
        let door = fleetd_gates::land::duty::LandDuty::with_homes(&fleet_home, &fab_home).with_seal(landtell::seal(state_root));
        let (seal, reader) = (landtell::seal(state_root), Arc::clone(&keeper));
        let try_out: fleetd_actuators::fire_cure::TryOut = Arc::new(move |ask| {
            let tip = fleetd_land::kinds::Oid::try_from(ask.commit.to_owned())?;
            fleetd_gates::land::stand::try_out(&fleet_home, ask.project, ask.by, (ask.from, &tip), &*seal, ask.wait).map_err(|why| why.0)
        });
        let enter: fleetd_actuators::fire_cure::Enter = Arc::new(move |ask| {
            use fleetd_gates::land::next::HandedIn;
            let (landed, lines) = match door.enter_made(ask.by, (ask.from, ask.branch, ask.commit), ask.wait).map_err(|why| why.0)? {
                HandedIn::Answered(landed, lines) => (landed, lines),
                HandedIn::Not(why) => (false, vec![why]),
                HandedIn::Sent(why) => return Err(why),
            };
            Ok(fleetd_actuators::fire_cure::Entered { landed, lines, reader: reader() })
        });
        fleetd_actuators::fire_cure::WithEngine { try_out, enter }
    };
    d14::mount(
        bones,
        &d14::Resident {
            setting,
            tell: landtell::bones(chat_dir, state_root),
            engine: Some(engine),
            desk: landtell::main_reds(chat_dir, state_root, global, keeper, away(global, chat_dir)),
            experts_dir: global.to_path_buf(),
            seats_state_root: state_root.to_path_buf(),
            expert_expire_every_s: None,
        },
    )
    .map_err(|e| format!("duty 14 resident: {e}"))
}

struct RegistryNamesBody(fleetd_store::resident::RegistryNamesPass);

impl fleetd_bones::clock::Body for RegistryNamesBody {
    fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        match self.0.tick() {
            Ok(fleetd_store::resident::PublishOutcome::Changed(_)) => fleetd_bones::clock::Outcome::Changed,
            Ok(fleetd_store::resident::PublishOutcome::Unchanged(_)) => fleetd_bones::clock::Outcome::Unchanged,
            Err(why) => fleetd_bones::clock::Outcome::Failed(why),
        }
    }
}

fn mount_duty11_bodies(bones: &fleetd_bones::Bones, global: &Path, state_root: &Path) -> Result<(), String> {
    use fleetd_bones::{clock, loops, tails};
    use fleetd_store::resident;
    // The fab global dir the settings door writes fab's ledger under: main's one fab-home rule for a global dir
    // (fleetd_infra::fabhome::for_global, as SettingsDuty::new reads it), its `_global`.
    let fab_global = Some(fleetd_infra::fabhome::for_global(global).join("_global"));
    let sources = resident::settings_duty_sources(global, fab_global.as_deref())
        .into_iter()
        .map(|(product, path)| {
            let decode: tails::Decoder = Box::new(move |line, _| {
                let evs = resident::decode_settings_duty_line(product, line)
                    .map(|e| loops::RawEvent { etype: e.etype.into(), at: e.at, key: e.key, data: e.data })
                    .into_iter()
                    .collect();
                loops::DecodeAction::Events(evs)
            });
            (format!("settings-duty-{product}"), path, decode)
        })
        .collect();
    tails::mount_custom(bones, "settings-duty-<product>", resident::SETTINGS_DUTY_DOC, sources)
        .map_err(|e| format!("duty 11 settings-duty: {e}"))?;
    let pass = resident::RegistryNamesPass::new(global, fab_global.as_deref(), &state_root.join(listen::SOCKET_REL[0]));
    let inputs = pass.inputs().iter().cloned().map(clock::Input::File).collect();
    bones
        .mount("timer:pass:registry-names", clock::Mount {
            inputs,
            due_in: None,
            at_start: true,
            doc: resident::REGISTRY_NAMES_DOC.to_owned(),
            body: Box::new(RegistryNamesBody(pass)),
        })
        .map_err(|e| format!("duty 11 registry-names: {e}"))
}

/// `run`, with the release-selected estate home (`--registry-binding-home <home>`): the served front's one
/// composition input. The command line's words are read by `invocation::parse` before this is called.
pub fn run_estate(estate_home: Option<&Path>) -> i32 {
    // Before any thread: every thread inherits the mask, so the control signals reach only the wait below. A child a
    // duty starts gets std's empty mask at exec, so it still takes its own SIGTERM.
    let mut signals = match fleetd_infra::signals::ControlSignals::block_before_threads() {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("fleetd: signals: {e}");
            return 1;
        }
    };
    startlog::begin();
    // The start composes on a thread of its own, so this thread's sigwait hears a stop signal during it: a start that
    // is slow on a real estate is stopped by the service manager's SIGTERM, never only by its SIGKILL. The start
    // thread inherits the mask, so the signal still reaches only the wait below.
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    // The state root, once this start holds its store: only then is the phase record there its own to write.
    let own_root = Arc::new(std::sync::OnceLock::new());
    let holds = Arc::clone(&own_root);
    let estate_home = estate_home.map(Path::to_path_buf);
    let starting = std::thread::Builder::new().name("fleetd-start".into()).spawn(move || {
        // A reload's next front holds what it needs to run the release it replaces in its place, should it fail once its
        // gate opened (handover.rs Fallback): by then it alone holds the socket.
        let fallback = std::env::var_os(listen::ACCEPT_GATE_ENV)
            .is_some_and(|v| !v.is_empty())
            .then(handover::Fallback::take)
            .flatten();
        let started = listen::state_root_from_env().and_then(|root| {
            let global = listen::global_dir_from_env()?;
            let settings = settings::Settings::load(&global)?;
            // fleetd.keep_awake's macOS half: caffeinate holds idle sleep off for exactly this front's life.
            #[cfg(target_os = "macos")]
            if settings.keep_awake {
                settings::hold_awake(std::process::id());
            }
            if let Err(e) = fleetd_infra::nofile::raise_soft_limit(settings.nofile) {
                eprintln!("fleetd: nofile (fleetd.nofile={}): {e}", settings.nofile);
            }
            let chat_dir = root.join(&settings.chat_dir);
            let gated = std::env::var_os(listen::ACCEPT_GATE_ENV).is_some_and(|v| !v.is_empty());
            // A first start has no installer to make the root. Create only missing directories, never through a link.
            // A handover must find the existing estate, and every start still checks ownership and privacy before use.
            if !gated && std::fs::symlink_metadata(&root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                fleetd_seats::home::create_private_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
            }
            listen::check_private(&root)?;
            if !gated {
                if let Err(e) = crate::phase::forget_stop(&root) {
                    eprintln!("fleetd: start: the mark of the last stop stays until this start serves: {e}");
                }
            }
            // The global's own state folder, private from its first making: the duties write beneath it with a plain
            // create_dir_all as they compose and once the front serves (their held runs), and the first of them to make
            // it would leave it open to other users.
            {
                use std::os::unix::fs::DirBuilderExt;
                let dir = global.join(".state");
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                        return Err(format!("{}: {e}", dir.display()));
                    }
                    _ => {}
                }
            }
            for why in listen::lay_shared_state(&global, &root) {
                eprintln!("fleetd: start: shared state: {why}");
            }
            // The chat store private, the bar every owner-away write passes (fleetd-chat owneraway::private_parent).
            for why in listen::lay_private_chat(&global, &root) {
                eprintln!("fleetd: start: chat store: {why}");
            }
            let early = if gated {
                None
            } else {
                // No front is beside a cold start, but a killed one can leave a child that holds the lock until its exec.
                let until = std::time::Instant::now() + handover::fallback_store_wait().unwrap_or(settings.store_lock_wait);
                // A start on the manager's socket (a restart, or the release a failed next front fell back to) has no front
                // beside it: an engine that reads busy is waited out, as past a gate.
                let busy_until = listen::activated().then(|| std::time::Instant::now() + settings.handover_arm);
                let store = server::take_identity_store(&root, settings.stop_poll, Some(until), busy_until)
                    .map_err(|e| not_started(&root, install_kind(&global), e))?;
                holds.get_or_init(|| root.clone());
                // Once we hold the writer lock, announce an activated start before composing the duties. Callers then
                // wait through compose, but a second activation that the store refuses cannot overwrite the serving
                // front's record. Self-binding fronts still announce only after the bind (server::start).
                if listen::activated() {
                    if let Err(e) = crate::phase::announce_start(&root) {
                        eprintln!("fleetd: start: serve phase: {e}; a restart's callers read no start until the front is built");
                    }
                }
                Some(store)
            };
            // Only the start that holds the store owns the log: a second `fleetd` typed beside a running one has failed above,
            // its words still on its terminal. A reload's next front inherits standard error as it is.
            if !gated && install_kind(&global) == fleetd_infra::install_kind::InstallKind::Local {
                if let Err(e) = fleetd_infra::hand_start::take_terminal(&root.join(startlog::HAND_LOG)) {
                    eprintln!("fleetd: start: no log file for the start's own lines, so they stay here: {e}");
                }
            }
            startlog::stage("identity store");
            let opening_slot = Arc::new(std::sync::OnceLock::new());
            let web_slots = server::WebStackSlots::default();
            let (duties, stack_hub) = compose_with_hub_and_opening(
                &global,
                &root,
                &chat_dir,
                true,
                true,
                estate_home.as_deref(),
                Some(Arc::clone(&opening_slot)),
                Some(web_slots.clone()),
                None,
            )?;
            let front = server::start_with_opening(&root, &global, duties, Some(opening_slot), Some(web_slots))?;
            // The duties sign their rows with it and only read it: without it a new home hears nothing of its landings.
            if let Err(e) = fleetd_chat::machinekey::ensure(&root) {
                eprintln!("fleetd: start: the machine key: {e}; what lands is told to nobody until it is there");
            }
            let live_attempts = Arc::downgrade(&front.attempts());
            fleetd_bones::stack_pass::look::bind_attempt_reader(
                &stack_hub,
                fleetd_bones::stack_pass::deadlines::AttemptRead::new(move || {
                    live_attempts.upgrade().and_then(|a| a.oldest_running_attempt()).map(|o| {
                        fleetd_bones::stack_pass::deadlines::RunningAttemptSample {
                            age_s: o.age_s,
                            running: o.running,
                            op: o.op,
                            verb: o.verb,
                        }
                    })
                }),
            );
            #[cfg(debug_assertions)]
            startlog::hold_after_ready();
            front.record(&global)?;
            let unread = settings::unread_entries(&global);
            startlog::announce_unread_settings(&global, &unread);
            startlog::welcome(&unread);
            let store = match early {
                Some(store) => store,
                None => fleetd_seats::identity::store::shared::at(&root).map_err(|e| format!("identity store: {}", e.text()))?,
            };
            Ok((front, store))
        });
        let (front, store) = match started {
            Ok(started) => started,
            Err(e) if listen::gate_opened() => {
                let why = match fallback {
                    Some(fallback) => {
                        let budget = listen::global_dir_from_env()
                            .and_then(|global| settings::Settings::load(&global))
                            .unwrap_or_else(|_| settings::Settings::defaults());
                        fallback.run_previous(&e, handover::store_wait(budget.stop_budget + budget.stop_active))
                    }
                    None => "no previous release was named to fall back to".to_owned(),
                };
                fleetd_infra::hand_start::say(&format!("fleetd: start: {e}, after the gate opened, and the socket has no front: {why}"));
                std::process::exit(1);
            }
            Err(e) => {
                fleetd_infra::hand_start::say(&format!("fleetd: start: {e}"));
                std::process::exit(1);
            }
        };
        let accepting = Arc::clone(&front);
        let serving = std::thread::Builder::new().name("fleetd-accept".into()).spawn(move || {
            let served = accepting.serve();
            if !accepting.closing() {
                fleetd_infra::hand_start::say(&format!("fleetd: serve: the accept loop ended with no stop ({served:?})"));
                std::process::exit(1);
            }
        });
        if let Err(e) = serving {
            fleetd_infra::hand_start::say(&format!("fleetd: no thread to accept on: {e}"));
            std::process::exit(1);
        }
        let _ = started_tx.send((front, store));
    });
    if let Err(e) = starting {
        eprintln!("fleetd: no thread to start on: {e}");
        return 1;
    }
    use fleetd_infra::signals::ControlSignal;
    let mut served = None;
    loop {
        let signal = signals.wait().unwrap_or_else(|e| {
            eprintln!("fleetd: signals: {e}; stopping");
            ControlSignal::Terminate
        });
        let front = take_front(&mut served, &started_rx);
        // Started by hand, a hangup is the terminal closing, never a service manager's reload: it stops as Ctrl-C does.
        if signal != ControlSignal::Reload || fleetd_infra::hand_start::log().is_some() {
            break;
        }
        let Some((front, store)) = front else {
            eprintln!("fleetd: reload: the front is still starting; nothing is handed over");
            continue;
        };
        let (next, failed) = match handover::reload(front) {
            handover::Reload::Kept(why) => {
                eprintln!("fleetd: reload: this front serves on: {why}");
                // Arm the watchdog again at once if the reload disarmed it to name the next front: its timer starts now,
                // with no keepalive from here, so a loop that wedged meanwhile is restarted one timeout later.
                front.watchdog().release();
                continue;
            }
            handover::Reload::Yielded(next) => (next, false),
            handover::Reload::Lost(next, why) => {
                eprintln!("fleetd: reload: {why}");
                (next, true)
            }
        };
        let budget = front.settings.stop_budget;
        let finished = front.finish_within(budget);
        hand_on_checks();
        // The exit tail, bounded by handover::EXIT_TAIL so the next front's store wait (handover::store_wait) always
        // outlasts this process: what is left past it ends with the exit, which lets the store go too.
        let (tail_done, tail) = std::sync::mpsc::channel();
        let (tail_front, tail_store) = (Arc::clone(front), Arc::clone(store));
        let spawned = std::thread::Builder::new().name("fleetd-exit-tail".into()).spawn(move || {
            fleetd_infra::dutyio::fold("fleetd-exit-tail", || {
            // A drain that finished leaves no call writing the store: retire it if handover's pre-go retire did not
            // already close it (idempotent; keeps the retired handle in HELD until exit). A drain that did not finish
            // may leave a call inside the store, whose lock a close would wait on: that store is let go by the exit.
            if finished {
                tail_store.retire_within(handover::EXIT_TAIL);
            }
            // A handed stop skips registry.stop(); end any ephemeral child a duty left running while sparing the
            // successor front and live Headless seat panes.
            let keep = handed_keep_pids(next, &tail_front.state_root, listen::global_dir_from_env().ok().as_deref());
            let _ = tail_done.send(fleetd_infra::proc::end_children_except(&keep));
            });
        });
        let ended = match spawned {
            Ok(_) => tail.recv_timeout(handover::EXIT_TAIL).ok(),
            Err(e) => {
                eprintln!("fleetd: reload: no thread for the exit tail ({e}); exiting");
                None
            }
        };
        match (finished, ended) {
            (_, None) => eprintln!(
                "fleetd: reload: the exit tail ran past {} s; exiting with it unfinished",
                handover::EXIT_TAIL.as_secs_f64()
            ),
            (false, Some(ended)) => eprintln!(
                "fleetd: reload: past fleetd.stop_budget_s ({} s) with the duties' stop unfinished; ended children {ended:?}; exiting",
                budget.as_secs_f64()
            ),
            (true, Some(ended)) if !ended.is_empty() => eprintln!("fleetd: reload: ended ephemeral children {ended:?}; exiting"),
            (true, Some(_)) => {}
        }
        return i32::from(failed);
    }
    // A stop on purpose is said in the log and marked beside the state, so that no agent takes it for a crash and starts the
    // server again. A closed terminal is no such word: a lost connection closes one too.
    let asked = signals.asked();
    if let Some(signal) = asked {
        let how = if signal == "interrupt" { "Ctrl-C, SIGINT" } else { "SIGTERM" };
        let at = fleetd_infra::time::UtcTimestamp::now().map_or_else(String::new, |t| format!(" at {t}"));
        fleetd_infra::hand_start::say(&format!("fleetd: stop: stopped on purpose ({how}){at}"));
    }
    // A stop of a start past its ready stage stops its front as a served one (it said READY=1, so the service manager
    // expects STOPPING=1): take_front waited for it.
    let Some((front, store)) = served else {
        // Stopped mid-start: nothing serves yet, so there is nothing to drain. What a duty started is ended, and the
        // process exits with the start unfinished (its socket and phase records are a stale front's, which the next start
        // takes over as after any crash).
        startlog::stage("stopped before the start finished");
        let ended = fleetd_infra::proc::end_left_children("fleetd", &[]);
        eprintln!("fleetd: stop: a stop signal during the start; ended children {ended:?}; exiting");
        if let (Some(signal), Some(root)) = (asked, own_root.get()) {
            if let Err(e) = crate::phase::stopped_mid_start(root, signal) {
                eprintln!("fleetd: stop: no mark that this stop was asked for: {e}");
            }
        }
        return 0;
    };
    if let Some(signal) = asked {
        front.asked_to_stop(signal);
    }
    let budget = front.settings.stop_budget;
    let stopped = front.stop_within(budget);
    hand_on_checks();
    if stopped {
        store.close();
        // A child a duty left running is in a process group of its own and is not armed to die with this process, so a
        // finished stop ends it too, as a reload does.
        let keep = handed_keep_pids(std::process::id(), &front.state_root, listen::global_dir_from_env().ok().as_deref());
        let ended = fleetd_infra::proc::end_left_children("fleetd", &keep);
        if !ended.is_empty() {
            eprintln!("fleetd: stop: ended ephemeral children {ended:?}; exiting");
        }
    } else {
        // The signal is heard on this thread's sigwait, never on a work thread, so a wedged duty cannot hold it; what a
        // duty started is ended here, since a child started during the stop never got the service manager's SIGTERM.
        let ended = fleetd_infra::proc::end_left_children("fleetd", &[]);
        eprintln!(
            "fleetd: stop: past fleetd.stop_budget_s ({} s) with the duties' stop unfinished; ended children {ended:?}; exiting",
            budget.as_secs_f64()
        );
    }
    0
}

/// Before what the duties started is ended: a check that is killed here has said nothing, and the next front asks again.
fn hand_on_checks() {
    if let Ok(global) = listen::global_dir_from_env() {
        fleetd_hooks::editcheck::hand_on(&global, std::time::Duration::from_secs(1));
    }
}

/// A start the store refused, told as what it is: a disk that takes nothing, or Fleet already runs, where, and how to stop it.
/// Any other refusal, and a holder that names no live process, keeps its own words.
fn not_started(root: &Path, kind: fleetd_infra::install_kind::InstallKind, refused: String) -> String {
    use fleetd_infra::install_kind::InstallKind;
    use fleetd_seats::identity::store::code;
    if kind == InstallKind::Local && [code::STORAGE_IO, code::BACKPRESSURE].iter().any(|c| refused.contains(c)) {
        return format!("Fleet cannot write its data in {}: is the disk full or read-only? Nothing was started ({refused})", root.display());
    }
    let holder = phase::serving(root).filter(|_| refused.contains(code::WRITER_LOCKED));
    let Some((pid, console)) = holder else { return refused };
    let at = console.map_or_else(String::new, |url| format!(" at {url}"));
    match kind {
        InstallKind::Local => {
            format!("Fleet is already running{at} (process {pid}). To stop it, press Ctrl-C in its terminal, or run `kill {pid}`")
        }
        InstallKind::Deployed => format!("Fleet is already running{at} (process {pid}); its service starts and stops it ({refused})"),
    }
}

/// Which kind of install this front serves, by its release door's pointers (`seats.artifact_root` as the host override
/// has it, else as shipped).
fn install_kind(global: &Path) -> fleetd_infra::install_kind::InstallKind {
    use fleetd_infra::install_kind::InstallKind;
    const KEY: &str = "seats.artifact_root";
    let stated = match fleetd_infra::fs::read_regular(&global.join(settings::SETTINGS_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(_) => return InstallKind::of(None),
        Ok(bytes) => match fleetd_infra::json::decode(&bytes) {
            Ok(values) => values,
            Err(_) => return InstallKind::of(None),
        },
    };
    let now = fleetd_infra::time::now_epoch();
    let root = settings::until_view(&stated, now).get(KEY).cloned().or_else(|| {
        let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        catalog.default_of(KEY).map(fleetd_store::settings::val::to_serde)
    });
    let root = root.as_ref().and_then(|v| v.as_str()).filter(|root| !root.is_empty()).map(|root| global.join(root));
    InstallKind::of(root.as_deref())
}

/// The front the start handed over, taken by the signal wait when a signal comes.
fn take_front<'a, T>(served: &'a mut Option<T>, started: &std::sync::mpsc::Receiver<T>) -> Option<&'a T> {
    if served.is_none() {
        *served = match started.try_recv() {
            Ok(front) => Some(front),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                #[cfg(debug_assertions)]
                startlog::looked_for_the_front();
                if startlog::said_ready() {
                    started.recv().ok()
                } else {
                    None
                }
            }
        };
    }
    served.as_ref()
}

/// PIDs a front must spare when ending ephemeral children: the successor front `next` (a stop, which has none, names
/// itself) plus every live
/// `Headless` seat pane recorded under `<state_root>/panes` (and any `seats.headless_state_root` / `seats.state_root`
/// override in `<global>/settings.json`).
fn handed_keep_pids(next: u32, state_root: &Path, global: Option<&Path>) -> Vec<u32> {
    let mut roots = vec![state_root.to_path_buf()];
    if let Some(g) = global {
        if let Ok(bytes) = fleetd_infra::fs::read_regular(&g.join("settings.json")) {
            if let Ok(map) = fleetd_infra::json::decode::<serde_json::Map<String, serde_json::Value>>(&bytes) {
                for key in ["seats.headless_state_root", "seats.state_root"] {
                    if let Some(p) = map.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                        let pb = PathBuf::from(p);
                        if !roots.contains(&pb) {
                            roots.push(pb);
                        }
                    }
                }
            }
        }
    }
    let mut keep = vec![next];
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root.join("panes")) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else { continue };
            let Ok(rec) = fleetd_infra::json::decode::<serde_json::Value>(&bytes) else { continue };
            let Some(pid) = rec.get("pid").and_then(|v| v.as_u64()).and_then(|p| u32::try_from(p).ok()) else {
                continue;
            };
            let recorded = rec.get("start").and_then(|v| v.as_i64());
            let Some(actual) = fleetd_infra::proc::process_starttime(pid) else { continue };
            if recorded.is_none_or(|start| start == actual) {
                keep.push(pid);
            }
        }
    }
    keep.sort_unstable();
    keep.dedup();
    keep
}

#[cfg(test)]
mod pane_seat_places {
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn the_seat_bar_names_a_pane_scope_by_its_place_when_the_census_names_nobody() {
        let root = std::env::temp_dir().join(format!("current-pane-seat-places-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        fs::create_dir_all(state_root.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(global.join("keys")).unwrap();
        let (one, two) = ("orca_pty_orca_daemon_feed_341.scope", "orca_pty_orca_daemon_feed_342.scope");
        for (place, seat) in [(one, "fleet-main-neon"), (two, "beta-claude"), (two, "gamma-codex")] {
            fs::write(global.join("keys").join(format!("{seat}.json")), "{}").unwrap();
            let dir = global.join(".state/seat-places").join(place);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(seat), "").unwrap();
        }
        let seats = Arc::new(super::seats_duty(&global, &state_root, &chat));
        let seat_of = super::seat_births_resolver(seats, &global, &state_root, &chat);
        assert_eq!(seat_of(one).as_deref(), Some("fleet-main-neon"), "the census names nobody: the place's one seat");
        assert_eq!(seat_of(two), None, "a place two keyed seats recorded names neither");
        let _ = fs::remove_dir_all(&root);
    }
}

/// The composition census: every duty PLAN.md names (`DUTIES`) is either built into the server by `duties_at` (duty 1 by
/// `server::start`, which puts `FrontDuty` first) or carries a row in ledger/unwired-duties.jsonl naming its crate, its
/// owner and why it is not composed yet, pointing at a still-open row of its own duty in ledger/rows.jsonl. A duty crate
/// the server never constructs is a mechanism called by nothing: its tests pass and nothing it holds can answer, so it
/// must never read as served. A row whose duty is composed is stale and fails too: the list only shrinks.
#[cfg(test)]
mod wiring {
    use super::DUTIES;
    use serde::Deserialize;
    use std::collections::{BTreeMap, BTreeSet};

    /// The exemptions, one row per duty that is not composed yet.
    const UNWIRED: &str = include_str!("../../../../ledger/unwired-duties.jsonl");
    /// Each duty's crate.
    const CRATES: [(u8, &str); 14] = [
        (1, "fleetd-front"),
        (2, "fleetd-seats"),
        (3, "fleetd-fab"),
        (4, "fleetd-gates"),
        (5, "fleetd-bones"),
        (6, "fleetd-hooks"),
        (7, "fleetd-release"),
        (8, "fleetd-tasks"),
        (9, "fleetd-chat"),
        (10, "fleetd-planner"),
        (11, "fleetd-store"),
        (12, "fleetd-console"),
        (13, "fleetd-housekeeping"),
        (14, "fleetd-actuators"),
    ];
    /// Binary roots as checks/reach reads them: each crate with its own daemon binary (`fleetd`, `fabd`).
    const CHECK_SETTINGS: &str = include_str!("../../../../checks/settings.json");

    #[derive(Deserialize)]
    struct CheckSettings {
        binary_roots: Vec<String>,
    }

    #[derive(Deserialize)]
    struct Unwired {
        duty: u8,
        #[serde(rename = "crate")]
        krate: String,
        owner: String,
        why: String,
        row: String,
    }

    #[derive(Deserialize)]
    struct LedgerRow {
        id: String,
        current_duty: String,
        status: String,
    }

    /// The exemption rows, each checked: a duty PLAN.md names, its own crate, an owner and a reason, at most one row per
    /// duty, and a ledger row of that duty still open (`pending` or `rewrite`).
    fn exemptions(text: &str, ledger: &str) -> Result<BTreeMap<u8, Unwired>, String> {
        let open: BTreeMap<String, String> = ledger
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| fleetd_infra::json::decode::<LedgerRow>(l.as_bytes()).ok())
            .filter(|r| r.status == "pending" || r.status == "rewrite")
            .map(|r| (r.id, r.current_duty))
            .collect();
        let mut rows = BTreeMap::new();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let row: Unwired = fleetd_infra::json::decode(line.as_bytes())
                .map_err(|e| format!("unwired-duties line {}: {e}", n + 1))?;
            let at = format!("unwired-duties line {} (duty {})", n + 1, row.duty);
            if super::duty_name(row.duty).is_none() {
                return Err(format!("{at}: PLAN.md names no such duty"));
            }
            if !CRATES.contains(&(row.duty, row.krate.as_str())) {
                return Err(format!("{at}: {} is not the duty's crate", row.krate));
            }
            if row.owner.trim().is_empty() || row.why.trim().is_empty() {
                return Err(format!("{at}: an exemption names its owner and why"));
            }
            match open.get(&row.row) {
                Some(duty) if duty.starts_with(&format!("{:02}-", row.duty)) => {}
                Some(duty) => return Err(format!("{at}: ledger row {} is duty {duty}'s, not this duty's", row.row)),
                None => return Err(format!("{at}: ledger row {} is not an open row of ledger/rows.jsonl", row.row)),
            }
            if rows.insert(row.duty, row).is_some() {
                return Err(format!("{at}: two rows"));
            }
        }
        Ok(rows)
    }

    /// (the duties neither composed nor exempt, the exempt duties that are composed): both empty is a pass.
    fn census(composed: &BTreeSet<u8>, exempt: &BTreeSet<u8>) -> (Vec<u8>, Vec<u8>) {
        let unwired = DUTIES.iter().map(|(n, _)| *n).filter(|n| !composed.contains(n) && !exempt.contains(n)).collect();
        let stale = DUTIES.iter().map(|(n, _)| *n).filter(|n| composed.contains(n) && exempt.contains(n)).collect();
        (unwired, stale)
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("g5wiring{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        root
    }


    /// Every projection `fleet q` lists (the bare listing's first column) must route to a duty that serves it through
    /// the words router, and `fleet q <name>` must answer from the mounted projection, never the router's
    /// not_implemented.
    #[test]
    fn every_projection_fleet_q_lists_answers_through_the_words_router() {
        use crate::duty::{register, FrontDuty};
        use fleetd_infra::duty::{Call, Roster, WORDS_OP};
        use serde_json::json;
        use std::os::unix::fs::DirBuilderExt;
        use std::time::Instant;
        use std::{sync::Arc, time::Duration};
        struct NoRoster;
        impl Roster for NoRoster { fn known(&self, _: &str) -> Option<bool> { Some(false) } }

        let root = scratch("q-listing");
        let (global, state_root, chat) = (root.join("_global"), root.join("state-root"), root.join("state-root/chat"));
        for d in [&global, &state_root, &chat] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        let mut duties = crate::duties_at_kernel_if(&global, &state_root, &chat, true).expect("the kernel-mounted composition");
        duties.push(Arc::new(FrontDuty::new(Arc::default(), Arc::new(crate::heap::HeapCensus::new()),
                                            &global, &state_root, None, &chat)));
        let bones = duties.iter().find(|d| d.number() == 5).expect("duty 5 composed").clone();
        let caller0 = json!({"name": "q-listing-tester", "principal_id": "p", "capabilities": []});
        let qreq = json!({"words": ["q"]});
        let lans = bones.call(&Call { op: WORDS_OP, request: qreq.as_object().unwrap(), caller: Some(&caller0), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(10) }).unwrap_or_else(|e| panic!("fleet q listing: {:?}", e));
        let listing: Vec<String> = lans.get("lines").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let names: Vec<String> = listing.iter().skip(1)
            .filter(|l| !l.starts_with("kernel:") && !l.starts_with("clock:"))
            .filter_map(|l| l.split_whitespace().next().map(str::to_owned)).collect();
        assert!(names.contains(&"lane-end".to_string()), "the listing does not name lane-end: {listing:?}");
        let registry = register(&crate::routes::Table::ledger(), duties).expect("the duties register");
        let caller = json!({"name": "q-listing-tester", "principal_id": "p", "capabilities": []});
        let mut wrong = Vec::new();
        for name in &names {
            let req = json!({"words": ["q", name]});
            let map = req.as_object().unwrap();
            let served = match registry.route_words(map) {
                Ok(s) if !std::ptr::eq(s, &registry.front) => s,
                Ok(_) => { wrong.push(format!("fleet q {name}: routed to the front, not a duty")); continue; }
                Err(u) => { wrong.push(format!("fleet q {name}: not routed ({})", u.refusal.detail.unwrap_or_default())); continue; }
            };
            let ans = served.duty.call(&Call {
                op: WORDS_OP, request: map, caller: Some(&caller), roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            }).unwrap_or_else(|e| json!({"rc": 2, "notes": [format!("refusal {:?}", e)]}));
            let notes = ans.get("notes").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
            if notes.contains("not_implemented") || notes.contains("not served") || notes.contains("is not mounted") {
                wrong.push(format!("fleet q {name}: listed and not answered ({notes})"));
            }
        }
        registry.stop();
        let _ = std::fs::remove_dir_all(root);
        assert!(wrong.is_empty(), "every name `fleet q` lists must answer:\n{}", wrong.join("\n"));
    }

    #[test]
    fn every_duty_plan_names_is_composed_or_carries_a_named_exemption() {
        let root = scratch("census");
        let duties = super::duties(&root).unwrap();
        let mut composed: BTreeSet<u8> = duties.iter().map(|d| d.number()).collect();
        let settings: CheckSettings = fleetd_infra::json::decode(CHECK_SETTINGS.as_bytes()).unwrap();
        for root_crate in &settings.binary_roots {
            composed.extend(CRATES.iter().filter(|(_, krate)| krate == root_crate).map(|(duty, _)| *duty));
        }
        for duty in &duties {
            duty.stop();
        }
        let _ = std::fs::remove_dir_all(&root);
        let rows = exemptions(UNWIRED, crate::words::ROWS).unwrap();
        let (unwired, stale) = census(&composed, &rows.keys().copied().collect());
        let name = |n: &u8| format!("duty {n} ({})", super::duty_name(*n).unwrap_or("?"));
        assert!(
            unwired.is_empty() && stale.is_empty(),
            "composed by duties_at: {composed:?}. Built and called by nothing (compose it in duties_at, or add its row to \
             ledger/unwired-duties.jsonl with its owner and why): {}. Composed yet still exempt (delete the row): {}",
            unwired.iter().map(name).collect::<Vec<_>>().join(", "),
            stale.iter().map(name).collect::<Vec<_>>().join(", "),
        );
    }

    #[test]
    fn the_census_goes_red_on_an_unwired_duty_and_green_once_it_is_wired() {
        let all: BTreeSet<u8> = DUTIES.iter().map(|(n, _)| *n).collect();
        let mut composed = all.clone();
        composed.remove(&14);
        assert_eq!(census(&composed, &BTreeSet::new()), (vec![14], vec![]));
        assert_eq!(census(&all, &BTreeSet::new()), (vec![], vec![]));
        assert_eq!(census(&composed, &BTreeSet::from([14])), (vec![], vec![]));
        assert_eq!(census(&all, &BTreeSet::from([14])), (vec![], vec![14]));
    }

    #[test]
    fn an_exemption_names_its_own_crate_owner_reason_and_open_row() {
        let ledger = concat!(
            r#"{"id": "a", "current_duty": "13-gc-health-housekeeping", "status": "pending"}"#,
            "\n",
            r#"{"id": "b", "current_duty": "13-gc-health-housekeeping", "status": "keep_whole"}"#,
            "\n",
            r#"{"id": "c", "current_duty": "12-console", "status": "pending"}"#,
        );
        let row = |krate: &str, owner: &str, id: &str| {
            serde_json::json!({"duty": 13, "crate": krate, "owner": owner, "why": "lands separately", "row": id})
                .to_string()
        };
        assert!(exemptions(&row("fleetd-housekeeping", "neon", "a"), ledger).is_ok());
        assert!(exemptions(&row("fleetd-console", "neon", "a"), ledger).is_err(), "another duty's crate");
        assert!(exemptions(&row("fleetd-housekeeping", " ", "a"), ledger).is_err(), "no owner");
        assert!(exemptions(&row("fleetd-housekeeping", "neon", "b"), ledger).is_err(), "a closed row");
        assert!(exemptions(&row("fleetd-housekeeping", "neon", "c"), ledger).is_err(), "another duty's row");
        assert!(exemptions(&row("fleetd-housekeeping", "neon", "z"), ledger).is_err(), "no such row");
        let one = row("fleetd-housekeeping", "neon", "a");
        assert!(exemptions(&format!("{one}\n{one}"), ledger).is_err(), "two rows");
    }
}

#[cfg(test)]
mod tests {
    use crate::routes::{Serve, Table};
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn a_start_of_an_unreadable_row_is_refused_not_taken_as_the_seat_own_project() {
        use fleetd_seats::duty::SeatsDuty;
        let root = std::env::temp_dir().join(format!("g5-front-borrowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = root.join("state");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        // The seat's own project is `fleet`; the row is of another project, `shop`, with a checkout of its own.
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut seat_rec = serde_json::json!({"v": 2, "seat": "seat-a", "project": "fleet"}).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "seat-a", &mut seat_rec).unwrap();
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"shop": {"name": "shop", "path": "/srv/shop"}}}).to_string()).unwrap();
        // One row of the seat's own project, and one of another project's.
        let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
        let mut ledger = fleetd_tasks::ledger::Ledger::open(global.join("follow.jsonl"), bounds).unwrap();
        let _held = ledger.lock().unwrap();
        for row in [
            serde_json::json!({"id": "task/1", "kind": "task", "state": "open", "owner": "seat-a", "project": "fleet"}),
            serde_json::json!({"id": "task/2", "kind": "task", "state": "open", "owner": "seat-a", "project": "shop"}),
        ] {
            ledger.append(row.as_object().unwrap()).unwrap();
        }
        drop(_held);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let seats = SeatsDuty::new(&global, &state_root, None);
        // A row of the seat's own project still gives Ok(None): it is not borrowed.
        assert_eq!(super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/1"), Ok(None));
        // A row of another project is borrowed, with that project's checkout.
        let (proj, repo, may_land) = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/2").unwrap().expect("task/2 is borrowed");
        assert_eq!((proj.as_str(), repo.as_deref(), may_land), ("shop", Some(std::path::Path::new("/srv/shop")), false));
        // An unknown row and a row without a project are refused, naming the row and ending as a launch refusal does.
        let unknown = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/99").unwrap_err();
        assert!(unknown.contains("task/99") && unknown.ends_with(fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING), "{unknown}");
        let bounds2 = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
        let mut ledger2 = fleetd_tasks::ledger::Ledger::open(global.join("follow.jsonl"), bounds2).unwrap();
        let _held2 = ledger2.lock().unwrap();
        ledger2.append(serde_json::json!({"id": "task/3", "kind": "task", "state": "open", "owner": "seat-a"}).as_object().unwrap()).unwrap();
        drop(_held2);
        let no_project = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/3").unwrap_err();
        assert!(no_project.contains("task/3") && no_project.ends_with(fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING), "{no_project}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autoswitch_owner_page_requires_phone_acknowledgement() {
        use super::PhoneOutcome::{Held, NotSent, Sent};
        use fleetd_planner::autoswitch::{Seams, NOT_BOUND};
        use std::{path::Path, sync::Arc};

        let root = Path::new("/nonexistent/autoswitch-owner-page-fixture");
        let seats = Arc::new(fleetd_seats::SeatsDuty::new(root, root, None));
        let title = "Fleet needs attention";
        let body = "Check the fleet's switch status.";
        let unbound = super::AutoswitchSeams::new(Arc::clone(&seats));
        assert_eq!(unbound.page_owner(title, body), Err(NOT_BOUND.into()));

        for (outcome, rc, line, expected) in [
            (Sent, 0, "transport accepted", Ok("paged")),
            (Held, 0, "held for the digest", Err("held by the phone policy")),
            (NotSent, 0, "pushed: contradictory reply", Err("duty 14 did not acknowledge phone delivery")),
            (NotSent, 1, "no transport accepted", Err("duty 14 did not acknowledge phone delivery")),
        ] {
            let push = Arc::new(move |sent_body: &str, kind: &str, source: &str, sent_title: &str| {
                assert_eq!((sent_body, kind, source, sent_title), (body, "storm", "autoswitch", title));
                (super::CliAnswer::out(rc, vec![line.into()]), outcome)
            });
            let bound = super::AutoswitchSeams::new(Arc::clone(&seats)).with_owner_push(push);
            assert_eq!(bound.page_owner(title, body).as_deref().map_err(String::as_str), expected);
        }
    }

    #[test]
    fn the_ledger_marks_duty_exactly_the_ops_the_composed_duties_answer() {
        let root = std::env::temp_dir().join(format!("g5duties{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let duties = super::duties(&root).unwrap();
        let mut answered: Vec<&str> = duties.iter().flat_map(|d| d.ops().to_vec()).collect();
        answered.sort();
        let table = Table::ledger();
        let mut marked: Vec<&str> = table
            .iter()
            .filter(|r| r.serve == Serve::Duty)
            .map(|r| r.op.as_str())
            .collect();
        marked.sort();
        assert_eq!(marked, answered);
        for duty in &duties {
            duty.stop();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The kernel's escalation seat lookup reads duty 4's one lookup (`escalation::lead`).
    #[test]
    fn the_lane_slot_lead_is_the_escalation_seat() {
        let home = std::env::temp_dir().join(format!("g5slotlead{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-route"}"#).unwrap();
        // The fleet home and fab home named outright: the runner's own FAB_HOME is not this fleet's.
        let lead = super::escalation_lead_at(home.clone(), home.clone());
        assert_eq!(lead(), Ok(Some("seat-route".to_owned())));
        std::fs::write(global.join("settings.json"), "{}").unwrap();
        assert_eq!(lead(), Ok(None), "no seat named is none, never a guess");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn temp_global(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("_global");
        std::fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(&global).unwrap();
        (base, global)
    }

    #[test]
    fn wall_door_tick_and_compose_do_not_reparse_shipped_settings_catalog() {
        let (wall_base, wall_root) = temp_global("g5walldoor-tick");
        let chat = wall_root.join("chat");
        let bones = fleetd_bones::Bones::start(&wall_root).unwrap();
        let seats = std::sync::Arc::new(super::seats_duty(&wall_root, &wall_root, &chat));
        let shared_duty = std::sync::Arc::new(fleetd_store::SettingsDuty::new(&wall_root));
        let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::clone(&shared_duty));
        assert_eq!(
            setting.found("fleetd.chat_dir"),
            Some(serde_json::Value::String("chat".to_owned()))
        );
        assert_eq!(setting.found("no.such.setting.key"), None);
        super::mount_wall_door(&bones, &seats, std::sync::Arc::new(|| Ok(Default::default())), &wall_root, &setting, &chat, &wall_root).unwrap();
        drop(setting);
        assert_eq!(
            std::sync::Arc::strong_count(&shared_duty),
            2,
            "WallDoor must hold the shared Arc<SettingsDuty> directly"
        );
        for target in 1..=2 {
            bones.ask("timer:kernel:tick:wall-door").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while bones.job("timer:kernel:tick:wall-door").is_none_or(|j| j.runs < target)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let runs = bones.job("timer:kernel:tick:wall-door").map_or(0, |j| j.runs);
        assert!(runs >= 2, "wall-door tick did not run twice (runs={runs})");
        assert_eq!(
            std::sync::Arc::strong_count(&shared_duty),
            2,
            "WallDoor::run must keep reusing the shared Arc<SettingsDuty> across ticks"
        );
        bones.stop();
        let _ = std::fs::remove_dir_all(&wall_base);
    }

    #[test]
    fn a_red_after_a_settings_write_is_cured_under_the_new_value() {
        let root = std::env::temp_dir().join(format!("g5-duty14-live-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        // The landing engine's log of a project whose main is where this checkout's origin is: green once, red since, nobody guilty.
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&root).args(args).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "https://example.test/live.git"]);
        let (green, red) = ("a".repeat(40), "b".repeat(40));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let place = |commit: &str| serde_json::json!({"commit": commit, "tree": commit, "parent": green});
        let landed = |commit: &str| serde_json::json!({"landed": {"change": commit, "author": "", "place": place(commit), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 0, "waited": []}});
        let answered = |commit: &str, answer: &str| serde_json::json!({"answered": {"check": {"test": ["live", "suite", "a::b"]}, "place": place(commit), "answer": answer, "runner": "box", "job": "job_1a2b3c", "started_ms": now, "ended_ms": now, "core_ms": 1}});
        let hunted = serde_json::json!({"hunted": {"test": ["live", "suite", "a::b"], "first_red": red, "end": "no_change"}});
        let events = [landed(&green), answered(&green, "passed"), landed(&red), answered(&red, "failed"), answered(&red, "failed"), hunted];
        let rows: String = events.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": now, "event": e}))).collect();
        std::fs::create_dir_all(global.join("land")).unwrap();
        std::fs::write(global.join("land/live.jsonl"), rows).unwrap();
        let project = serde_json::json!({"url": "https://example.test/live", "trunk": "main", "secrets": [], "types": [], "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
        let mut settings = serde_json::json!({"fire.cure_red": true, "land.next.projects": [format!("live={project}")]});
        let write = |doc: &serde_json::Value| std::fs::write(global.join("settings.json"), doc.to_string()).unwrap();
        write(&settings);
        let bones = std::sync::Arc::new(fleetd_bones::Bones::start(&global).unwrap());
        let duty = std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = crate::residentpasses::Setting::from_duty(duty);
        super::resident(&bones, &global, &state_root, &chat_dir, &setting).unwrap();

        // The checkout holds no such tip, so a cure that reads the new settings ends in that no, asking no model.
        settings["fire.repo"] = serde_json::json!(root);
        let seat = global.join("seats/local-one");
        std::fs::create_dir_all(&seat).unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::write(seat.join("config.yaml"), "port: 9\n").unwrap();
        std::fs::write(state_root.join("seats/local-one.json"), serde_json::json!({"seat": "local-one", "directory": seat}).to_string()).unwrap();
        settings["fire.cure_model"] = serde_json::json!("seat:local-one:qwen4-35b-a3b");
        settings["fire.land_classes"] = serde_json::json!({"add": ["t"], "drop": []});
        write(&settings);
        bones.ask(fleetd_actuators::resident::LAND_RED_SUB).unwrap();

        let home = fleetd_actuators::fire::FireHome::open(global.join("fire")).unwrap();
        let id = fleetd_actuators::resident::land_red_trajectory_id("main: live suite a::b", &red);
        let end = crate::testwait::until("the cure's own end", || {
            let events = home.log_ledger(&id).verify_and_read().unwrap_or_default();
            events.into_iter().find(|e| e.kind == "cure_no" || e.kind == "cure_unready")
        });
        bones.stop();
        let why = end.payload["why"].as_str().unwrap_or_default();
        assert!(end.kind == "cure_no" && why.contains(&format!("the tip {red} is not in")), "{}: {why}", end.kind);
        assert_eq!(end.payload["open"], serde_json::json!(["t"]), "the class a person opened is open to the loop");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The bound tick over a real estate: a Grok seat whose page rounds its weekly wait to two days, and the pane host's
    /// usage record naming that pool's reset hours earlier.
    #[test]
    fn the_wall_door_rests_a_seat_until_its_own_pools_metered_reset() {
        let (base, root) = temp_global("g5walldoor-meter");
        let put = |rel: &str, doc: serde_json::Value| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, doc.to_string()).unwrap();
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64().floor();
        let reset = now + 30_000.0;
        put("seats/walled-seat.json", serde_json::json!({"v": 2, "seat": "walled-seat", "harness": "vendor-cli", "cli": "grok", "worktree": "/w", "session": "s-1"}));
        put(".state/reflex-state/s-1/counters.json", serde_json::json!({"call-edges": 2, "turn-ended-at": now - 900.0, "turn-ended-error": "rate_limit",
            "turn-ended-prompt": "p-1", "turn-ended-text": "API Error: 429 You hit your weekly limit. Resets in 2 days"}));
        put(".state/longtail-usage.json", serde_json::json!({"v": 1, "at": now - 60.0, "accounts": {}, "why": null, "families": {
            "grok": {"provider": "grok", "status": "ok", "error": null, "updated_at": now - 60.0, "retry_at": null, "buckets": [],
                     "windows": [{"label": "7d", "used_pct": 100.0, "window_min": 10080, "reset_at": reset}]}}}));
        let chat = root.join("chat");
        let bones = fleetd_bones::Bones::start(&root).unwrap();
        let seats = std::sync::Arc::new(super::seats_duty(&root, &root, &chat));
        let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::new(&root)));
        super::mount_wall_door(&bones, &seats, std::sync::Arc::new(|| Ok(Default::default())), &root, &setting, &chat, &root).unwrap();
        bones.ask("timer:kernel:tick:wall-door").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while bones.job("timer:kernel:tick:wall-door").is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        bones.stop();
        let rest = fleetd_seats::wake::read::rest_record(&root, "walled-seat");
        let fleetd_seats::wake::Reader::Read(rest) = rest else { panic!("the wall door rested it: {rest:?}") };
        assert_eq!(rest.until, Some(reset + 60.0), "the meter's reset and the wall's grace, not the page's two days: {}", rest.because);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One claude seat over a real process: its pane a headless one, its turn ended by an API error that dates a wall
    /// `wall_s` ahead, and the wall door mounted as the live front mounts it. HOME is the fixture's.
    struct WalledSeat {
        base: std::path::PathBuf,
        root: std::path::PathBuf,
        bones: fleetd_bones::Bones,
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    }

    const WALLED_SID: &str = "7d0f3a52-1111-4222-8333-94a5b6c7d8e9";

    impl Drop for WalledSeat {
        fn drop(&mut self) {
            self.bones.stop();
            let mut child = self.child.lock().unwrap();
            let _ = std::process::Command::new("kill").args(["-9", "--", &format!("-{}", child.id())]).status();
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    impl WalledSeat {
        fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }
        fn stamp(at: f64) -> String { fleetd_seats::wake::rest::epoch_ts(at) }

        fn put(&self, rel: &str, doc: serde_json::Value) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, doc.to_string()).unwrap();
        }

        fn hooks(&self, doc: serde_json::Value) { self.put(&format!(".state/reflex-state/{WALLED_SID}/counters.json"), doc); }

        /// `runs`: the shell line its process is. `calls`: transcript records after its first reply.
        fn new(tag: &str, runs: &str, calls: &[serde_json::Value]) -> WalledSeat {
            Self::with_seats(tag, runs, calls, live_duty)
        }

        fn with_lanes(
            tag: &str,
            runs: &str,
            calls: &[serde_json::Value],
            seats: &'static (dyn Fn(&std::path::Path) -> fleetd_seats::SeatsDuty + Sync),
        ) -> WalledSeat {
            Self::with_seats(tag, runs, calls, move |root, child, pid, start| {
                seats(root).with_runtime("/proc".into(), live_census(child, pid, start), std::sync::Arc::new(|| Ok(Vec::new())))
            })
        }

        fn with_seats(
            tag: &str,
            runs: &str,
            calls: &[serde_json::Value],
            duty: impl Fn(&std::path::Path, std::sync::Arc<std::sync::Mutex<std::process::Child>>, u32, u64) -> fleetd_seats::SeatsDuty + 'static,
        ) -> WalledSeat {
            use std::os::unix::process::CommandExt;
            let (base, root) = temp_global(&format!("g5wallstop-{tag}"));
            let child = std::process::Command::new("bash").args(["-c", runs]).process_group(0)
                .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
            let pid = child.id();
            let start = u64::try_from(fleetd_infra::proc::process_starttime(pid).unwrap()).unwrap();
            let child = std::sync::Arc::new(std::sync::Mutex::new(child));
            let seat = WalledSeat { base, bones: fleetd_bones::Bones::start(&root).unwrap(), root: root.clone(), child: std::sync::Arc::clone(&child) };
            let home = root.join("home");
            std::fs::create_dir_all(root.join("tree")).unwrap();
            seat.put("settings.json", serde_json::json!({"seats.pane_host": "headless", "seats.integrator_seat": "operator",
                "seats.relaunch_now_settle_s": 0, "seats.presence_settle_s": 0.1}));
            seat.put("seats/walled-seat.json", serde_json::json!({"v": 2, "seat": "walled-seat", "harness": "claude-native", "worktree": root.join("tree"),
                "session": WALLED_SID, "session_pid": pid, "config_home": home, "pane_host": "headless", "handle": "pane_1"}));
            std::fs::create_dir_all(root.join("panes")).unwrap();
            std::fs::write(root.join("panes/pane_1.log"), "idle\n").unwrap();
            seat.put("panes/pane_1.json", serde_json::json!({"handle": "pane_1", "pid": pid, "start": start, "cwd": root.join("tree"), "log": root.join("panes/pane_1.log")}));
            // Its last reply comes before the wall [`Self::due`] dates: one after it would be the served turn that ends the wall.
            let then = Self::now() - 7200.0;
            let mut lines = vec![
                serde_json::json!({"type": "user", "uuid": "u1", "sessionId": WALLED_SID, "timestamp": Self::stamp(then), "message": {"role": "user", "content": "go on"}}),
                serde_json::json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": WALLED_SID, "timestamp": Self::stamp(then + 1.0), "message": {"role": "assistant", "content": [{"type": "text", "text": "on it"}]}}),
            ];
            lines.extend(calls.iter().cloned());
            let project = home.join("projects/-tree");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join(format!("{WALLED_SID}.jsonl")), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
            let chat = root.join("chat");
            let mut duty = duty(&root, std::sync::Arc::clone(&child), pid, start);
            duty.timings.relaunch_now_exit_s = Some(8.0);
            duty.timings.relaunch_now_look_s = Some(0.1);
            duty.timings.relaunch_draft_wait_s = Some(0.5);
            duty.timings.wall_continue_retry_s = Some(0);
            duty.timings.wall_cover_after_s = Some(0.0);
            let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::new(&root)));
            super::mount_wall_door(&seat.bones, &std::sync::Arc::new(duty), std::sync::Arc::new(|| Ok(Default::default())), &root, &setting, &chat, &root).unwrap();
            seat
        }

        fn wall(&self) {
            self.hooks(serde_json::json!({"call-edges": 2, "turn-ended-at": Self::now() - 60.0, "turn-ended-error": "rate_limit", "turn-ended-prompt": "p-1",
                "turn-ended-text": "API Error: 429 You hit your weekly limit. Resets in 2 days"}));
        }
    }

    /// The fixture seat's live process, read from `/proc` as the live front's is.
    fn live_census(
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
        pid: u32,
        start: u64,
    ) -> std::sync::Arc<dyn Fn(&std::path::Path) -> fleetd_seats::census::Census + Send + Sync> {
        std::sync::Arc::new(move |_| {
            let mut census = fleetd_seats::census::Census::default();
            if child.lock().unwrap().try_wait().unwrap().is_none() {
                census.by_seat.insert("walled-seat".into(), vec![pid as i32]);
                census.rows.push(fleetd_seats::census::Row {
                    pid: pid as i32, ppid: 1, starttime: start, comm: "claude".into(), kind: fleetd_seats::census::Kind::Anthropic, cli: "claude", seat: Some("walled-seat".into()),
                    home: None, attribution: "env", session: Some(WALLED_SID.into()), session_via: Some("harness"), family_env: None, session_shared: false,
                    harness_pid: None, cwd: None, pane: Some("pane_1".into()), leader: None, parent_pid: None, headless: false, child: false,
                });
            }
            census
        })
    }

    /// The fixture seat's own duty: its live process read from `/proc`, as the live front's is.
    fn live_duty(
        root: &std::path::Path,
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
        pid: u32,
        start: u64,
    ) -> fleetd_seats::SeatsDuty {
        super::seats_duty(root, root, &root.join("chat"))
            .with_runtime("/proc".into(), live_census(child, pid, start), std::sync::Arc::new(|| Ok(Vec::new())))
    }

    impl WalledSeat {

        /// One run of the mounted door's tick.
        fn look(&self) {
            const TICK: &str = "timer:kernel:tick:wall-door";
            let runs = self.bones.job(TICK).map_or(0, |j| j.runs);
            self.bones.ask(TICK).unwrap();
            Self::until(|| self.bones.job(TICK).is_some_and(|j| j.runs > runs));
            assert!(self.bones.job(TICK).is_some_and(|j| j.runs > runs), "the wall door's tick did not run");
        }

        /// Waits for `seen`, at most 40 s; the caller asserts what it waited for.
        fn until(seen: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
            while !seen() && std::time::Instant::now() < deadline { std::thread::park_timeout(std::time::Duration::from_millis(10)); }
        }

        fn runs(&self) -> bool { self.child.lock().unwrap().try_wait().unwrap().is_none() }
        fn entry(&self) -> serde_json::Value {
            let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(self.root.join(".state/wall-door.json")).unwrap()).unwrap();
            doc["walled-seat"].clone()
        }

        /// The door's own rest over a wall that ended a minute ago, its turn still owed.
        fn due(&self) {
            let (at, until) = ((Self::now() - 7000.0).floor(), (Self::now() - 60.0).floor());
            let rest = fleetd_seats::wake::rest::mark(&self.root, "walled-seat", "walled", fleetd_seats::walldoor::BY, "derived", Some(until), at).unwrap();
            self.put(".state/wall-door.json", serde_json::json!({"walled-seat": {"until": until, "since": at - 60.0, "rest_at": rest.at, "resume_at": until,
                "resumed": null, "released": null, "stopped": false, "rerouted": [], "source": "its error"}}));
        }

        /// The lanes a seat's own session carries: one subagent brief naming `branch`, on disk where the memo says.
        fn lanes(&self, branch: &str) {
            let sess = self.root.join("home/projects/-tree/sess");
            std::fs::create_dir_all(sess.join("subagents")).unwrap();
            std::fs::write(
                sess.join("subagents/agent-walllane.jsonl"),
                format!("{}\n", serde_json::json!({"type": "user", "timestamp": WalledSeat::stamp(Self::now() - 600.0),
                    "message": {"role": "user", "content": format!("Work on lane {branch} and land it.")}})),
            )
            .unwrap();
            self.put(
                ".state/stopguard-slots-walled-seat.json",
                serde_json::json!({"v": 1, "seat": "walled-seat", "at": Self::now(),
                    "subagents": {"transcript_path": sess.join("../sess.jsonl").to_string_lossy(), "session_id": "sess"}}),
            );
        }
    }

    #[test]
    fn a_walled_seat_is_stopped_so_its_own_timer_runs_no_further_turn() {
        // The process is its timer: each beat is a turn it would run into the wall.
        let beats = std::env::temp_dir().join(format!("g5wallstop-beats-{}", std::process::id()));
        let _ = std::fs::remove_file(&beats);
        let e = WalledSeat::new("timer", &format!("while :; do echo turn >> {}; sleep 0.1; done", beats.display()), &[]);
        let ran = || std::fs::read_to_string(&beats).unwrap_or_default().lines().count();
        WalledSeat::until(|| ran() > 0);
        assert!(ran() > 0, "control: its timer runs turns");
        // The page that seat read, its reset a bare Shanghai clock three days ahead.
        let mut seat: serde_json::Value = serde_json::from_slice(&std::fs::read(e.root.join("seats/walled-seat.json")).unwrap()).unwrap();
        seat["provider"] = serde_json::json!("zai");
        e.put("seats/walled-seat.json", seat);
        let reset = (WalledSeat::now() + 3.0 * 86_400.0).floor();
        let clock = WalledSeat::stamp(reset + 8.0 * 3600.0).replace('T', " ").replace('Z', "");
        e.hooks(serde_json::json!({"call-edges": 2, "turn-ended-at": WalledSeat::now() - 60.0, "turn-ended-error": "rate_limit", "turn-ended-prompt": "p-1",
            "turn-ended-text": format!("API Error: Request rejected (429) · [1310][Weekly/Monthly Limit Exhausted. Your limit will reset at {clock}][20261219043656538dbc16815e4f7c]")}));
        e.look();
        assert_eq!(e.entry()["resume_at"], serde_json::json!(reset + 60.0), "the page's own date: {}", e.entry());
        assert!(!e.runs(), "a walled seat's process is stopped, and its timer with it: {}", e.entry());
        let _ = std::fs::remove_file(&beats);
        assert_eq!(e.entry()["stopped"], serde_json::json!(true), "{}", e.entry());
    }

    // danger: reached-people: without this test a walled seat's lanes read as empty, so its in-flight work is never offered to anyone.
    #[test]
    fn a_walled_seat_has_its_lanes_read_and_posted_for_reroute() {
        let cell: &'static std::sync::OnceLock<fleetd_planner::RunningReader> = Box::leak(Box::new(std::sync::OnceLock::new()));
        let _ = cell.set(std::sync::Arc::new(|_: &serde_json::Value, _: f64| Ok(Default::default())));
        let bound: &'static (dyn Fn(&std::path::Path) -> fleetd_seats::SeatsDuty + Sync) = Box::leak(Box::new(move |root: &std::path::Path| {
            let root = root.to_path_buf();
            super::seats_duty(&root, &root, &root.join("chat"))
                .with_lane_rows(std::sync::Arc::new(move |seat: &str| super::wall_seat_lane_rows(&root, cell, seat)))
        }));
        let e = WalledSeat::with_lanes("walllanes", "exec sleep 600", &[], bound);
        e.lanes("lane/wall-lane-cure-1225");
        e.wall();
        e.look();
        let rerouted = e.entry()["rerouted"].clone();
        assert!(rerouted.as_array().is_some_and(|rows| rows.iter().any(|r| r.as_str().is_some_and(|s| s.contains("lane/wall-lane-cure-1225")))),
            "its lane was read and posted for reroute: {rerouted} (why: {}) entry: {}", e.entry()["lanes_why"], e.entry());
        assert!(e.entry()["lanes_why"].is_null(), "a read ledger names no reason it did not read: {}", e.entry());
    }

    /// A background shell of the seat still runs at the wall: it is named, nothing is killed, and the door stops the seat on
    /// a later tick once the shell has ended.
    #[test]
    fn a_walled_seat_with_a_running_tool_call_is_not_killed_until_the_call_ends() {
        let at = WalledSeat::stamp(WalledSeat::now() - 6000.0);
        let calls = [
            serde_json::json!({"type": "assistant", "uuid": "a2", "parentUuid": "a1", "sessionId": WALLED_SID, "timestamp": at, "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_bg", "name": "Bash", "input": {"command": "sleep 600", "description": "a long build", "run_in_background": true}}]}}),
            serde_json::json!({"type": "user", "uuid": "u2", "parentUuid": "a2", "sessionId": WALLED_SID, "timestamp": at, "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_bg", "content": "ok"}]}, "toolUseResult": {"backgroundTaskId": "bg1"}}),
        ];
        let e = WalledSeat::new("tool", "bash -c 'sleep 600; : /shell-snapshots/snapshot-x' & wait; exec sleep 600", &calls);
        e.wall();
        e.look();
        assert!(e.runs(), "a seat with a running tool call is not killed: {}", e.entry());
        let said = e.entry()["stop"].as_str().unwrap_or("").to_owned();
        assert!(said.contains("not stopped") && said.contains("a long build"), "what holds it is named: {said}");
        let pid = e.child.lock().unwrap().id();
        let kids = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
        for kid in kids.split_whitespace() { let _ = std::process::Command::new("kill").args(["-9", kid]).status(); }
        // Bash reaps the call and becomes the plain sleep: it has no child left.
        let children = || std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
        WalledSeat::until(|| children().trim().is_empty());
        assert!(e.runs() && children().trim().is_empty(), "control: the seat outlives its tool call");
        e.look();
        assert!(!e.runs() && e.entry()["stopped"] == serde_json::json!(true), "the next tick stops it: {}", e.entry());
    }

    /// It is tried again and is done only when the seat's model answers.
    #[test]
    fn a_resume_is_not_done_until_the_seat_answers() {
        let e = WalledSeat::new("resume", "exec sleep 600", &[]);
        let now = WalledSeat::now();
        // Busy: a turn opened before the wall's end is still open.
        e.hooks(serde_json::json!({"call-edges": 2, "turn-opened-at": now - 90.0, "turn-ended-at": now - 7000.0}));
        e.due();
        e.look();
        assert!(e.entry()["resumed"].is_null(), "a busy pane took no line: {}", e.entry());
        // Refusing: its turn ended, and the pane host takes no typed line.
        e.hooks(serde_json::json!({"call-edges": 2, "turn-opened-at": now - 90.0, "turn-ended-at": now - 80.0}));
        e.look();
        assert!(e.entry()["resumed"].is_null() && e.entry()["released"].is_null(), "a refused line resumed nothing: {}", e.entry());
        assert_eq!(e.entry()["resume_tries"], serde_json::json!(2), "each is one try: {}", e.entry());
        // It answers: its own model turn after the wall's end.
        let transcript = e.root.join(format!("home/projects/-tree/{WALLED_SID}.jsonl"));
        let mut text = std::fs::read_to_string(&transcript).unwrap();
        text.push_str(&format!("{}\n", serde_json::json!({"type": "assistant", "uuid": "a9", "sessionId": WALLED_SID, "timestamp": WalledSeat::stamp(WalledSeat::now()),
            "message": {"role": "assistant", "content": [{"type": "text", "text": "back"}]}})));
        std::fs::write(&transcript, text).unwrap();
        e.look();
        assert!(e.entry()["resumed"].is_number(), "it answered: {}", e.entry());
    }

    #[test]
    fn handed_keep_pids_spares_next_and_live_headless_panes_with_pid_reuse_guard() {
        let root = std::env::temp_dir().join(format!("g5handedkeep{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        let override_state = root.join("headless-override");
        let global = root.join("_global");
        std::fs::create_dir_all(state.join("panes")).unwrap();
        std::fs::create_dir_all(override_state.join("panes")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("settings.json"),
            fleetd_infra::json::encode(&serde_json::json!({
                "seats.headless_state_root": override_state.display().to_string(),
            }))
            .unwrap(),
        )
        .unwrap();
        let me = std::process::id();
        let my_start = fleetd_infra::proc::process_starttime(me).expect("own starttime");
        // Live pane under state_root with matching start time -> kept.
        std::fs::write(
            state.join("panes/pane_live.json"),
            fleetd_infra::json::encode(&serde_json::json!({"handle": "pane_live", "pid": me, "start": my_start}))
                .unwrap(),
        )
        .unwrap();
        // Stale pane with mismatched start time (PID reuse) -> NOT kept.
        std::fs::write(
            state.join("panes/pane_reused.json"),
            fleetd_infra::json::encode(&serde_json::json!({
                "handle": "pane_reused",
                "pid": me,
                "start": my_start + 999,
            }))
            .unwrap(),
        )
        .unwrap();
        // Live pane under override root -> kept (spawn a real sleeper to get a distinct PID).
        let mut kid = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let kid_pid = kid.id();
        let kid_start = fleetd_infra::proc::process_starttime(kid_pid).expect("kid starttime");
        std::fs::write(
            override_state.join("panes/pane_override.json"),
            fleetd_infra::json::encode(&serde_json::json!({
                "handle": "pane_override",
                "pid": kid_pid,
                "start": kid_start,
            }))
            .unwrap(),
        )
        .unwrap();
        // Dead PID -> NOT kept.
        std::fs::write(
            override_state.join("panes/pane_dead.json"),
            fleetd_infra::json::encode(&serde_json::json!({"handle": "pane_dead", "pid": 999_999_999u64, "start": 1}))
                .unwrap(),
        )
        .unwrap();
        let next = 424242u32;
        let keep = super::handed_keep_pids(next, &state, Some(&global));
        let _ = kid.kill();
        let _ = kid.wait();
        let _ = std::fs::remove_dir_all(&root);
        let mut expected = vec![me, kid_pid, next];
        expected.sort_unstable();
        assert_eq!(keep, expected);
    }
}

#[cfg(test)]
mod conflict_arrived_seam {
    use std::path::Path;

    #[test]
    fn dispatch_slot_budget_uses_the_planner_limit_and_fails_closed() {
        let root = std::env::temp_dir().join(format!("g5-front-dispatch-slots-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"subagent_cap.by_family":["a=4","b=-1","c=0"]}"#).unwrap();
        let tasks = fleetd_tasks::Tasks::open(&root);
        assert!(tasks.slot_budget("a").unwrap_err().contains("not bound"));
        let planner = std::sync::Arc::new(fleetd_planner::Planner::new(&root));
        tasks.with_slot_budget_reader(super::slot_budget_reader(&planner));
        assert_eq!(tasks.slot_budget("a"), Ok(4));
        assert_eq!(tasks.slot_budget("c"), Ok(0));
        assert!(tasks.slot_budget("b").unwrap_err().contains("no numbered slots"));
        assert!(tasks.slot_budget("absent").unwrap_err().contains("did not read"));
        drop(planner);
        assert!(tasks.slot_budget("a").unwrap_err().contains("stopped"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A fleet home for lane-fill: `settings` over its task and slot folders.
    fn lane_estate(tag: &str, mut settings: serde_json::Value) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("g5-front-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["fab", "slots", "seats", "chat", ".state/rulehost"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        settings["tasks.fab_home"] = serde_json::json!(root.join("fab"));
        settings["planner.slots_dir"] = serde_json::json!(root.join("slots"));
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        root
    }

    fn lane_seat(root: &Path, seat: &str, family: &str, project: &str) {
        std::fs::write(root.join(format!("seats/{seat}.json")), serde_json::json!({"v": 1, "seat": seat, "harness": "vendor-cli",
            "directory": format!("/home/op/dev/{project}"), "family": family, "project": project, "pane_host": "fleet-panes",
            "imported_from": "roster", "minted": "2026-11-20T10:00:00Z", "updated": "2026-12-02T23:00:00Z"}).to_string()).unwrap();
        let path = root.join("chat/.roster.json");
        let mut roster: serde_json::Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}));
        roster[seat] = serde_json::json!({});
        std::fs::write(path, roster.to_string()).unwrap();
    }

    fn lane_rows(root: &Path, rows: &[serde_json::Value]) {
        let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
        let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
        let _held = ledger.lock().unwrap();
        for row in rows {
            ledger.append(row.as_object().unwrap()).unwrap();
        }
    }

    // danger: money: lane-fill and the spawn door counted apart: one read a seat full while the other had free places, or
    // lane-fill read the family word where the door read the measured ceiling.
    // danger: refusal: without a waiting ceiling of 1, lane-fill keeps starting helpers on a full local card.
    #[test]
    fn lane_fill_counts_the_places_the_spawn_door_counts_and_an_unread_count_is_no_place() {
        use serde_json::{json, Value};
        let now = fleetd_infra::time::now_epoch();
        let door = fleetd_hooks::chains::door_taken(10, 12, Some(4), Some("counted"), &std::collections::BTreeMap::new());
        // seat, its word, the published count (with its age in seconds), then cap, running, free and under.
        let cases = [
            ("uncounted", 4, None, json!([4, null, null, false])),
            ("room", 4, Some((10.0, json!({"running": 1}))), json!([4, 1, 3, true])),
            ("full", 4, Some((5.0, json!({"running": 4}))), json!([4, 4, 0, false])),
            ("one-parked", 4, Some((3.0, json!({"running": 4, "waiting": 1}))), json!([4, 3, 1, true])),
            ("stale", 4, Some((420.0, json!({"running": 3}))), json!([4, null, null, false])),
            ("away", 4, None, json!([1, 0, 1, true])),
            ("away-busy", 4, None, json!([1, 1, 0, false])),
            ("measured", 16, Some((5.0, json!({"running": 2}))), json!([2, 2, 0, false])),
            ("counted", 10, Some((35.0, json!({"running": 12, "waiting": 4, "helpers": 5, "effective": 10,
                "subagents": {"session_id": "s", "transcript_path": "/nowhere/s.jsonl"}}))), json!([10, door, 10 - door, true])),
        ];
        let caps: Vec<String> = cases.iter().map(|c| format!("{}={}", if c.0 == "measured" { "claude" } else { c.0 }, c.1)).collect();
        let root = lane_estate("onecount", json!({"subagent_cap.by_family": caps}));
        std::fs::write(root.join(".state/rulehost/seat-facts.json"), json!({"at": now, "max_age_s": 600.0,
            "seats": {"measured": {"lanes_ceiling": 2, "ceiling_source": "mode claude SIP"}}}).to_string()).unwrap();
        std::fs::create_dir_all(root.join("remote-seat/gates")).unwrap();
        for seat in ["away", "away-busy"] {
            std::fs::write(root.join(format!("remote-seat/gates/{seat}.json")), "{}").unwrap();
        }
        let _turn = fleetd_infra::fs::LockGuard::try_exclusive(&root.join("remote-seat/gates/away-busy.turns")).unwrap();
        for (seat, _, memo, _) in &cases {
            // A measured ceiling binds under the family's word, as a proxy seat carries it.
            lane_seat(&root, seat, if *seat == "measured" { "claude" } else { seat }, "proj-a");
            if let Some((age, count)) = memo {
                let mut memo = count.clone();
                (memo["v"], memo["seat"], memo["at"]) = (json!(1), json!(seat), json!(now - age));
                std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), seat), memo.to_string()).unwrap();
            }
        }
        let tasks = fleetd_tasks::Tasks::open(&root);
        let planner_lock: std::sync::OnceLock<std::sync::Arc<fleetd_planner::Planner>> = std::sync::OnceLock::new();
        let unbound = super::lanefill_read_seat(&root, "room", now, &planner_lock, &tasks, None, 8, true);
        assert_eq!((&unbound["cap"], &unbound["under"]), (&Value::Null, &json!(false)), "{unbound}");
        let planner = std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|seat: &str| Ok(if seat == "counted" { 5 } else { 0 }))),
            ..Default::default()
        }));
        let _ = planner_lock.set(std::sync::Arc::clone(&planner));
        for (seat, _, _, want) in &cases {
            let got = super::lanefill_read_seat(&root, seat, now, &planner_lock, &tasks, None, 8, true);
            assert_eq!(&json!([got["cap"], got["running"], got["free"], got["under"]]), want, "{seat}: {got}");
            if want[2] == 0 {
                let free = || super::seat_lanes(&root, seat, now, &planner, &planner.resident().held(), true)
                    .map(|l| l.free.unwrap()).map_err(|(_, why)| why);
                let launched = super::launch_on_a_taken_lane(&root, seat, "task/99", now, 120.0, free, || Ok("pane-bad".into()));
                assert_eq!(launched, Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()), "{seat}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lane_fill_hands_out_only_rows_that_can_start_own_rows_first() {
        use serde_json::json;
        let now = 1_800_000_000.0;
        let mut settings = json!({"subagent_cap.by_family": ["gemini-agy=4", "ghost=4"], "chat.owner_names": ["quinn"],
            "runnext.move_seats": ["alpha-gemini"]});
        let root = lane_estate("offer", settings.clone());
        lane_seat(&root, "alpha-gemini", "gemini-agy", "alpha");
        let row = |n: u32, more: serde_json::Value| {
            let mut row = json!({"id": format!("task/{n}"), "kind": "task", "state": "open", "owner": "alpha-gemini",
                "priority": "P0", "created": 100.0, "project": "alpha", "criteria": ["the probe reads green"]});
            for (k, v) in more.as_object().unwrap() {
                row[k] = v.clone();
            }
            row
        };
        lane_rows(&root, &[
            // Prose holds nothing: a park is the typed blocker field.
            row(1, json!({"priority": "P1", "next": "parked behind the rollout"})),
            row(2, json!({"operation_blockers": [{"operation": "dispatch", "scope": {"task": "task/2"}, "state": "blocked", "why": "waits on the rollout"}]})),
            row(3, json!({"labels": ["waits:owner"]})),
            row(4, json!({"next": "waiting on quinn to choose plan"})),
            row(5, json!({"standdown": {"by": "lead", "reason": "provider hold", "until": now + 3600.0}})),
            row(6, json!({"criteria": []})),
            row(7, json!({"next": "BLOCKED: waiting on node"})),
            row(8, json!({"state": "done"})),
            row(9, json!({"project": "beta", "labels": ["lend"]})),
        ]);
        for seat in ["alpha-gemini", "ghost"] {
            std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), seat),
                json!({"v": 1, "seat": seat, "at": now - 5.0, "running": 1}).to_string()).unwrap();
        }
        let tasks = fleetd_tasks::Tasks::open(&root);
        let read = |seat: &str| {
            let planner_lock = std::sync::OnceLock::new();
            let _ = planner_lock.set(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
                helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
                ..Default::default()
            })));
            super::lanefill_read_seat(&root, seat, now, &planner_lock, &tasks, None, 8, true)
        };
        let got = read("alpha-gemini");
        assert_eq!((&got["rows"], &got["startable"]), (&json!(["task/1"]), &json!(["task/1"])), "{got}");
        let why = got["why"].as_str().unwrap_or("");
        assert!(why.contains("waits on the rollout") && why.contains("task/3") && why.contains("task/4"), "{got}");
        lane_rows(&root, &[row(1, json!({"comments": [{"at": now - 60.0, "by": "alpha-gemini", "text": "building it"}]}))]);
        let lock = std::sync::OnceLock::from(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
            ..Default::default()
        })));
        let own = super::lanefill_read_seat(&root, "alpha-gemini", now, &lock, &tasks, None, 8, false);
        assert_eq!((&own["startable"], &read("alpha-gemini")["startable"]), (&json!([]), &json!(["task/1"])), "{own}");
        // A ghost seat has no record, so which rows can start does not read: none is handed out, and it says so.
        let ghost = read("ghost");
        assert_eq!(ghost["startable_unread"], json!(true), "{ghost}");

        let moves = |comments: serde_json::Value| {
            lane_rows(&root, &[row(1, json!({"priority": "P1", "next": "parked behind the rollout", "comments": comments}))]);
            let got = read("alpha-gemini");
            got["revs"]["task/1"].as_str().unwrap_or_else(|| panic!("{got}")).split_once('/').unwrap().0.to_owned()
        };
        let own = json!({"at": 1.0, "by": "Alpha-Gemini", "text": "nothing started"});
        let start = moves(json!([]));
        assert_eq!(moves(json!([own])), start, "a seat's own comment made its row startable again");
        assert_ne!(moves(json!([own, {"at": 2.0, "by": "a-lead", "text": "use beta"}])), start, "somebody else's comment");

        lane_rows(&root, &[row(1, json!({"priority": "P1"}))]);
        settings["runnext.lend_projects"] = json!(["beta=gemini:1"]);
        settings["tasks.fab_home"] = json!(root.join("fab"));
        settings["planner.slots_dir"] = json!(root.join("slots"));
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        let got = read("alpha-gemini");
        assert_eq!((&got["rows"], &got["startable"]), (&json!(["task/1", "task/9"]), &json!(["task/1", "task/9"])), "{got}");
        lane_rows(&root, &[row(9, json!({"project": "beta", "labels": ["lend"]})), row(10, json!({"project": "beta", "labels": ["lend"]}))]);
        let lend = |word: &str| {
            std::fs::write(root.join("settings.json"), json!({"subagent_cap.by_family": ["gemini-agy=4"], "runnext.move_seats": ["alpha-gemini"],
                "runnext.lend_projects": [word], "tasks.fab_home": root.join("fab"), "planner.slots_dir": root.join("slots")}).to_string()).unwrap();
            let got = read("alpha-gemini");
            (got["startable"].to_string(), got["why"].as_str().unwrap_or("").to_owned())
        };
        let (startable, why) = lend("gamma=gemini:1");
        assert!(!startable.contains("task/9") && why.contains("task/9, task/10 (beta has no loan for gemini-agy)"), "{startable} {why}");
        let (startable, why) = lend("beta=gemini:1");
        assert!(startable.contains("task/9") && startable.contains("task/10") && !why.contains("left:"), "{startable} {why}");
        let take = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("loan-9"))]);
        fleetd_hooks::spawnreserve::reserve_with_rows(&fleetd_hooks::hubcost::trap_root(&root), 4, || Some(0), &take, Some("alpha-gemini"),
            &["task/9".to_owned()], Some("lane-fill"), 3600.0, now).unwrap();
        let (startable, why) = lend("beta=gemini:1");
        assert!(!startable.contains("task/10") && why.contains("task/10 (loan full, beta gemini 1 of 1)"), "{startable} {why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lanefill_and_bones_exclude_future_hour_live_and_task_waits_and_admit_after() {
        use serde_json::json;
        let ts = |s: &str| fleetd_tasks::clock::parse_stamp(s).unwrap();
        let before = ts("2026-12-30T13:30:00Z");
        let after_19 = ts("2026-12-30T19:01:00Z");
        let settings = json!({"subagent_cap.by_family": ["gemini-agy=4"], "runnext.move_seats": ["alpha-gemini"]});
        let root = lane_estate("waits17505", settings);
        lane_seat(&root, "alpha-gemini", "gemini-agy", "alpha");
        let sha = "d".repeat(40);
        let mk = |n: u32, more: serde_json::Value| {
            let mut row = json!({"id": format!("task/{n}"), "kind": "task", "state": "open", "owner": "alpha-gemini",
                "priority": "P1", "created": ts("2026-12-30T12:00:00Z"), "project": "alpha", "criteria": ["done"], "next": "act"});
            for (k, v) in more.as_object().unwrap() { row[k] = v.clone(); }
            row
        };
        lane_rows(&root, &[
            mk(1, json!({"after": ["at:2026-12-30T14:00:00Z"]})),
            mk(2, json!({"next": "not before 2026-12-30T19:00Z: upgrade"})),
            mk(3, json!({"after": [format!("live:{sha}")]})),
            mk(4, json!({"after": ["task/99"]})),
            mk(5, json!({"waits_for": "task/25014 disk cut", "due": ts("2026-12-30T14:00:00Z")})),
        ]);
        let tasks = fleetd_tasks::Tasks::open(&root);
        let read_at = |at: f64| {
            std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), "alpha-gemini"),
                json!({"v": 1, "seat": "alpha-gemini", "at": at - 5.0, "running": 1}).to_string()).unwrap();
            let lock = std::sync::OnceLock::from(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
                helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
                ..Default::default()
            })));
            super::lanefill_read_seat(&root, "alpha-gemini", at, &lock, &tasks, None, 8, true)
        };

        let s_before = read_at(before);
        assert_eq!(s_before["rows"], json!([]), "before hour rows must be empty: {s_before}");
        assert_eq!(s_before["startable"], json!([]), "before hour startable must be empty: {s_before}");
        let mut bones_before = fleetd_bones::lane_passes::LaneFillState::default();
        bones_before.apply(before, &s_before);
        assert!(!bones_before.seats.contains_key("alpha-gemini"), "bones line must not offer waiting rows before their hour");
        assert!(fleetd_tasks::resident::lanefill::startable_now(&root, &s_before).is_err(), "filler note must offer no waiting row before its hour");

        let s_after = read_at(after_19);
        assert_eq!(s_after["startable"], json!(["task/1", "task/2", "task/5"]), "after hour timed waits must be startable: {s_after}");
        let mut bones_after = fleetd_bones::lane_passes::LaneFillState::default();
        bones_after.apply(after_19, &s_after);
        assert_eq!(bones_after.seats["alpha-gemini"].startable.as_deref(), Some(&["task/1".to_owned(), "task/2".to_owned(), "task/5".to_owned()][..]));
        assert_eq!(fleetd_tasks::resident::lanefill::startable_now(&root, &s_after).unwrap(), vec!["task/1", "task/2", "task/5"]);

        // Once live:SHA and task/99 have after_freed stamped, they are admitted too.
        lane_rows(&root, &[
            mk(3, json!({"after": [format!("live:{sha}")], "after_freed": after_19 - 5.0})),
            mk(4, json!({"after": ["task/99"], "after_freed": after_19 - 5.0})),
        ]);
        let s_freed = read_at(after_19);
        assert_eq!(s_freed["startable"], json!(["task/1", "task/2", "task/3", "task/4", "task/5"]), "freed live/task waits must be startable: {s_freed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: a start slower than the reservation time deleted a newer start's reservation.
    // danger: money: two asks at one moment both got the last place, so a seat ran more helpers than its account carries.
    /// ONE PLACE, ONE GRANT: a place is reserved in one step on the one count before the start. Of two asks in one moment one
    /// is granted; the helper seen while its start still runs is not counted beside its reservation; a refused start gives
    /// the place back at once, and one whose front died gives it back after the time a start may take.
    #[test]
    fn a_place_is_reserved_before_the_start_and_given_back_by_a_failed_or_a_dead_one() {
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        let now = fleetd_infra::time::now_epoch();
        let root = std::env::temp_dir().join(format!("g5-front-reserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let slots = root.join("slots");
        for d in [&slots, &root.join("seats"), &root.join("chat")] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(root.join("settings.json"), json!({"planner.slots_dir": slots, "subagent_cap.by_family": ["seat-n=4"]}).to_string()).unwrap();
        std::fs::write(root.join("chat/.roster.json"), r#"{"seat-n": {}}"#).unwrap();
        std::fs::write(root.join("seats/seat-n.json"), json!({"v": 1, "seat": "seat-n", "harness": "vendor-cli", "directory": "/home/op/dev/proj-a",
            "family": "seat-n", "project": "proj-a", "pane_host": "fleet-panes", "imported_from": "roster",
            "minted": "2026-11-20T10:00:00Z", "updated": "2026-12-02T23:00:00Z"}).to_string()).unwrap();
        // The published count: two of the seat's own, none of fleet's. Its panes are read anew at every ask.
        std::fs::write(slots.join("stopguard-slots-seat-n.json"), json!({"v": 1, "seat": "seat-n", "at": now, "running": 2, "waiting": 0}).to_string()).unwrap();
        let panes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (seen, book) = (Arc::clone(&panes), root.clone());
        let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(Arc::new(move |seat: &str| {
                let rows = seen.lock().unwrap().clone();
                let starting = super::starting_rows(&book, seat, 120.0);
                Ok(rows.iter().filter(|row| !starting(row)).count() as i64)
            })),
            ..Default::default()
        });
        let free = |at: f64| super::seat_lanes(&root, "seat-n", at, &planner, &planner.resident().held(), true).map(|l| l.free.unwrap()).map_err(|(_, why)| why);
        let ask = |row: &str, at: f64, run: &dyn Fn() -> Result<String, String>| super::launch_on_a_taken_lane(&root, "seat-n", row, at, 120.0, || free(at), run);
        let runs = |row: &str| { panes.lock().unwrap().push(row.to_owned()); Ok(format!("pane-{row}")) };
        let lost = || Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned());

        // Two places free. The first helper runs before its start returned: it holds one place, not two.
        let first = ask("task/1", now, &|| { let ran = runs("task/1"); assert_eq!(free(now), Ok(2), "its reservation counts it"); ran });
        assert_eq!((first, free(now)), (Ok("pane-task/1".to_owned()), Ok(1)), "the running helper took its reservation over");

        // One place free: a refused start gives it back at once.
        // The agent's own spawn reads the same book while that start holds the last place, and gets none.
        let agent = || {
            let spawn = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("toolu_agent"))]);
            fleetd_hooks::spawnreserve::reserve(&fleetd_hooks::hubcost::trap_root(&root), 4, || Some(3), &spawn, Some("seat-n"), 120.0, now)
        };
        let refused = ask("task/2", now, &|| { assert_eq!(agent(), Ok(None), "the agent's spawn in the same look"); Err("no room".to_owned()) });
        assert_eq!(refused, Err("no room".to_owned()));
        // Two asks in one moment, over a published count that knows of neither: one grant.
        let gate = std::sync::Barrier::new(2);
        let got: Vec<_> = std::thread::scope(|s| {
            let asks: Vec<_> = ["task/3", "task/4"].into_iter().map(|row| {
                let (gate, ask, runs) = (&gate, &ask, &runs);
                s.spawn(move || { gate.wait(); ask(row, now, &|| { std::thread::park_timeout(std::time::Duration::from_millis(50)); runs(row) }) })
            }).collect();
            asks.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!((got.iter().filter(|g| g.is_ok()).count(), got.iter().filter(|g| **g == lost()).count()), (1, 1), "{got:?}");

        // A helper ends, and the front dies inside the next start: the place is held for the time a start may take, then free.
        panes.lock().unwrap().pop();
        let dead = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask("task/5", now, &|| panic!("planted: the front dies here"))));
        assert!(dead.is_err());
        assert_eq!(ask("task/6", now + 60.0, &|| panic!("held by the dead start")), lost());
        assert_eq!(ask("task/6", now + 121.0, &|| runs("task/6")), Ok("pane-task/6".to_owned()));

        // A start that returns after its time ran out releases only its own reservation, never a newer start's of that row.
        let now = now + 1000.0;
        let gates = [std::sync::Barrier::new(2), std::sync::Barrier::new(2), std::sync::Barrier::new(2)];
        let [reserved, first_done, checked] = &gates;
        let take = |at: f64, run: &dyn Fn()| super::launch_on_a_taken_lane(&root, "seat-n", "task/9", at, 120.0, || Ok(2), || {
            run();
            Ok("pane-9".into())
        });
        let (busy, third) = std::thread::scope(|s| {
            let second = s.spawn(move || {
                reserved.wait();
                take(now + 121.0, &|| { first_done.wait(); checked.wait(); })
            });
            assert!(take(now, &|| { reserved.wait(); first_done.wait(); }).is_ok());
            let busy = fleetd_hooks::spawnreserve::busy_row(&fleetd_hooks::hubcost::trap_root(&root), &["task/9".to_owned()], 120.0, now + 122.0).unwrap();
            let third = take(now + 122.0, &|| {});
            checked.wait();
            assert!(second.join().unwrap().is_ok());
            (busy, third)
        });
        assert!(busy.is_some(), "the late start deleted the newer start's reservation");
        assert!(third.as_ref().is_err_and(|e| e.contains("already worked by")), "{third:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: money: while one agent's start is in flight, another seat on its login must not take the same last place.
    #[test]
    fn door_b_on_counts_only_unpublished_sibling_starts_against_the_login() {
        use serde_json::json;
        let now = fleetd_infra::time::now_epoch();
        let root = std::env::temp_dir().join(format!("g5-doorb-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let put = |path: &str, doc: serde_json::Value| std::fs::write(root.join(path), doc.to_string()).unwrap();
        put("settings.json", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"], "capacity.door_b.mode": "on"}));
        for seat in ["seat-a", "seat-b"] {
            put(&format!("fleetd-front/seats/{seat}.json"), json!({"seat":seat, "family":"claude", "project":"fleet"}));
            put(&format!(".state/stopguard-slots-{seat}.json"), json!({"v":1, "seat":seat, "at":now - 5.0,
                "running": if seat == "seat-b" { 1 } else { 0 }, "helpers":0}));
        }
        let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|_| Ok(0))), ..Default::default()
        });
        let rec = json!({"id":"task/1", "project":"fleet", "title":"Normal work", "labels":[]});
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let ask = || super::launch_with_door_b(&root, "seat-a", "task/1", now, 120.0, &planner, Some(&rec), None, &tx,
            || panic!("legacy door"), || Ok("synthetic".to_owned()));
        let book = fleetd_hooks::hubcost::trap_root(&root);
        let hold = |id: &str, at| {
            let call = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!(id))]);
            assert!(matches!(fleetd_hooks::spawnreserve::reserve_with_rows(&book, 2, || Some(0), &call, Some("seat-b"),
                &[id.to_owned()], Some("lane-fill"), 120.0, at).unwrap(), fleetd_hooks::spawnreserve::ReserveRowResult::Reserved(_)));
        };
        hold("task/2", now - 10.0);
        assert_eq!(ask(), Ok("synthetic".to_owned()), "the sibling memo already counts the older take");
        hold("task/3", now);
        assert_eq!(ask(), Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()), "the newer take fills the login");
        std::fs::remove_dir_all(root).unwrap();
    }

    // danger: money: a second try must respect a shared login cap after try 1 launches (1-lane login refuses; 2-lane login admits).
    #[test]
    fn second_try_respects_shared_login_cap_after_first_try_launches() {
        use serde_json::json;
        let now = fleetd_infra::time::now_epoch();
        let run = |tag: &str, settings_doc: serde_json::Value, live_helpers: i64, sibling_take: bool| -> Result<String, String> {
            let root = std::env::temp_dir().join(format!("g5-second-login-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for dir in ["fleetd-front/seats", ".state"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
            std::fs::write(root.join("settings.json"), settings_doc.to_string()).unwrap();
            for seat in ["seat-a", "seat-b"] {
                std::fs::write(root.join(format!("fleetd-front/seats/{seat}.json")), json!({"seat": seat, "family": "claude", "project": "fleet"}).to_string()).unwrap();
                std::fs::write(root.join(format!(".state/stopguard-slots-{seat}.json")), json!({"v": 1, "seat": seat, "at": now - 5.0, "running": 0, "helpers": 0}).to_string()).unwrap();
            }
            let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
                helpers: Some(std::sync::Arc::new(move |s: &str| Ok(if s == "seat-a" { live_helpers } else { 0 }))),
                ..Default::default()
            });
            let held = planner.resident().held();
            if sibling_take {
                let book = fleetd_hooks::hubcost::trap_root(&root);
                let call = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("sib-take"))]);
                assert!(matches!(
                    fleetd_hooks::spawnreserve::reserve_with_rows(&book, 2, || Some(0), &call, Some("seat-b"), &["task/99".to_owned()], Some("lane-fill"), 120.0, now).unwrap(),
                    fleetd_hooks::spawnreserve::ReserveRowResult::Reserved(_)
                ));
            }
            let got = super::launch_second_try_on_login(&root, "seat-a", "task/17", now, 120.0, &planner, &held, || Ok("pane-b".to_owned()));
            let _ = std::fs::remove_dir_all(&root);
            got
        };
        // 1-lane shared login, try 1 already running (live_helpers = 1): try 2 must be refused.
        assert_eq!(
            run("cap1", json!({"subagent_cap.family_lanes": ["claude=1:override=owner"]}), 1, false),
            Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()),
            "1-lane shared login with try 1 running must refuse try 2"
        );
        // 2-lane shared login, try 1 already running (live_helpers = 1): try 2 allowed unless a sibling holds the 2nd lane.
        assert_eq!(
            run("cap2", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"]}), 1, false),
            Ok("pane-b".to_owned()),
            "2-lane shared login with try 1 running must admit try 2"
        );
        assert_eq!(
            run("cap2-sib", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"]}), 1, true),
            Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()),
            "sibling in-flight take consumes the 2nd shared login lane"
        );
        // No shared login cap: try 2 allowed even when seat own cap is full.
        assert_eq!(
            run("nologin", json!({"subagent_cap.by_family": ["seat-a=1"]}), 1, false),
            Ok("pane-b".to_owned()),
            "seat with no shared login cap admits try 2 on its card"
        );
    }

    // danger: stuck: with door B on, an unsure pool reading made the present count the limit, so every start was refused, and a row
    // another take works counted as a failed launch.
    #[test]
    fn door_b_on_starts_up_to_todays_limit_and_skips_a_busy_row() {
        let now = fleetd_infra::time::now_epoch();
        let root = std::env::temp_dir().join(format!("g5-doorb-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let put = |path: &str, doc: serde_json::Value| std::fs::write(root.join(path), doc.to_string()).unwrap();
        put("fleetd-front/seats/seat-s.json", serde_json::json!({"seat": "seat-s", "family": "claude", "project": "fleet"}));
        put("settings.json", serde_json::json!({"subagent_cap.by_family": ["seat-s=2"], "capacity.door_b.mode": "on"}));
        let running = |n: i64| put(".state/stopguard-slots-seat-s.json", serde_json::json!({"v": 1, "seat": "seat-s", "at": now, "running": n, "helpers": 0}));
        running(0);
        let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|_| Ok(0))),
            ..Default::default()
        });
        let rec = serde_json::json!({"id": "task/1", "project": "fleet", "title": "Normal work", "labels": []});
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let ask = |row: &str| super::launch_with_door_b(&root, "seat-s", row, now, 120.0, &planner, Some(&rec), None, &tx,
            || panic!("Mode::On never reads the legacy free callback"), || Ok("pane-1".to_owned()));
        // Another take holds task/9 in the one book both doors write.
        let book = fleetd_hooks::hubcost::trap_root(&root);
        let held = serde_json::Map::from_iter([("tool_use_id".to_owned(), serde_json::json!("pre-held-9"))]);
        fleetd_hooks::spawnreserve::reserve_with_rows(&book, 1, || Some(0), &held, Some("seat-s"), &["task/9".to_owned()], Some("lane-fill"), 120.0, now).unwrap();
        let busy = ask("task/9").unwrap_err();
        assert!(fleetd_tasks::resident::lanefill::is_row_skip_refusal(&busy), "{busy}");
        let _ = fleetd_hooks::spawnreserve::release(&book, "pre-held-9");
        // No pool was measured: the word of 2 stands, one is running, so one more starts and the next does not.
        running(1);
        assert_eq!(ask("task/1"), Ok("pane-1".to_owned()));
        running(2);
        assert_eq!(ask("task/1"), Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: money: a change of money or deletion lands and nobody of another family ever reads it.
    #[test]
    fn a_first_rank_change_nobody_read_starts_one_reader_of_another_family() {
        use fleetd_tasks::resident::lanefill::{Ledger, Nudge};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let root = std::env::temp_dir().join(format!("g5-front-reading-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (land, repo, global) = (root.join(fleetd_land::desk::DIR), root.join("repo"), root.join("_global"));
        std::fs::create_dir_all(&land).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(land.join("toy.json"), serde_json::json!({"unread": {"repo": repo, "main": "main", "since_ms": 0,
            "first": [{"money": ["pay.rs"]}], "last": [], "families": [["devin", "devin"], ["neon", "gemini"]], "wide": 9,
            "hold_ms": 600_000, "due_ms": 1, "at_once": 50, "fill_ms": 60_000}}).to_string()).unwrap();
        let record = fleetd_land::unread_book::of(&fleetd_land::desk::log_of(&root, "toy"));
        let id = "a".repeat(40);
        let change = serde_json::json!({"commit": {"id": id, "parents": [], "came_ms": 1000, "seat": "devin-x", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
        std::fs::write(&record, format!("{change}\n")).unwrap();

        let started: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, lives) = (Arc::clone(&started), Arc::clone(&alive));
        let nudge = Nudge {
            ledger: Ledger::under(&global), waker: None, tell: Arc::new(|_, _, _| Ok(())), lead: Arc::new(|_| Ok(None)),
            launch: Some(Arc::new(move |seat: &str, row: &str, _: Option<&str>| {
                log.lock().unwrap().push((seat.to_owned(), row.to_owned()));
                Ok("pane-1".to_owned())
            })),
            alive: Some(Arc::new(move |_| lives.load(Ordering::SeqCst))),
            hold: Some(Arc::new(|_, _| Ok(None))),
            worked: None, brought: None, helpers: None, active_helpers: None, lane_state: None, passed_over: None,
        };
        let (home, checkout) = (root.clone(), repo.clone());
        let asked = move |seat: &str, at: &std::path::Path, readers: &str| {
            let row = format!("toy={}", serde_json::json!({"url": checkout, "readers": readers}));
            super::reading_owed(&home, &["toy".to_owned()], &[row], &["devin".to_owned(), "gemini".to_owned()], seat, at, true, 5000).unwrap()
        };
        // From another project's checkout: read where the landing lets the estate read, never where its team alone may.
        assert_eq!(asked("neon-b", &root, "fleet")[0].changes.len(), 1);
        assert!(asked("neon-b", &root, "team").is_empty());
        let own = repo.clone();
        let owed: fleetd_tasks::resident::lanefill::ReadingOwed = Arc::new(move |seat: &str| Ok(asked(seat, &own, "team")));
        let samples = ["devin-a", "neon-b"].into_iter()
            .map(|seat| (seat.to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 4, "helpers": 0})))
            .collect();
        let look = |now: f64| nudge.reading(&owed, &samples, &Default::default(), now, 300.0);

        let first = look(1_800_000_000.0);
        assert_eq!(*started.lock().unwrap(), [("neon-b".to_owned(), "unread/toy".to_owned())], "{first:?}");
        assert_eq!(first.said["neon-b"], "reading: 1 first-rank changes of toy for neon-b");
        let second = look(1_800_000_300.0);
        assert_eq!(started.lock().unwrap().len(), 1, "{second:?}");

        let verdict = serde_json::json!({"verdict": {"at_ms": 2000, "by": "neon-b", "tip": id, "word": "clean", "saw": []}});
        std::fs::write(&record, format!("{change}\n{verdict}\n")).unwrap();
        alive.store(false, Ordering::SeqCst);
        let read = look(1_800_100_000.0);
        assert_eq!(started.lock().unwrap().len(), 1, "{read:?}");
        assert_eq!(read.said["neon-b"], "reading: no first-rank change is owed to neon-b");

        let ready = vec!["task/901".to_owned(), "task/902".to_owned()];
        let mut seats = fleetd_bones::lane_passes::LaneFillState::default();
        seats.seats.insert("neon-b".to_owned(), fleetd_bones::lane_passes::LaneFillRow {
            since: 0.0, at: 0.0, rows: ready.clone(), queued_n: ready.len(), owed_at: None, answer_s: 0.0,
            cap: Some(4), running: Some(0), alive: Some(0), helpers: 0, why: None, queued_set: None,
            headless_helpers: true, free: Some(1), headless_per_look: 1,
            startable: Some(ready.clone()), revs: Default::default(), headless_fail_stop: 0, far: None,
        });
        let tight = [
            ("devin-a".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 4, "helpers": 0})),
            ("neon-b".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 1, "helpers": 0})),
        ].into_iter().collect();
        let owed_change = |id: &str, came_ms: u64| serde_json::json!({"commit": {"id": id, "parents": [], "came_ms": came_ms,
            "seat": "devin-x", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
        let look_tight = |now: f64| nudge.reading(&owed, &tight, &seats, now, 300.0);

        // Not yet due (came 4999, due_ms 1, asked at 5000): its own ready rows do not hold the reader back.
        std::fs::write(&record, format!("{}\n", owed_change(&"b".repeat(40), 4999))).unwrap();
        let early = look_tight(1_800_200_000.0);
        assert_eq!(early.said["neon-b"], "reading: 1 first-rank changes of toy for neon-b", "{early:?}");
        assert_eq!(started.lock().unwrap().len(), 2, "{early:?}");

        // And with no free place at all, still nothing starts.
        let full = [("neon-b".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 4, "free": 0, "helpers": 0}))]
            .into_iter().collect();
        let full_look = nudge.reading(&owed, &full, &seats, 1_800_200_600.0, 300.0);
        assert!(full_look.said["neon-b"].contains("no place of neon-b is free"), "{full_look:?}");
        assert_eq!(started.lock().unwrap().len(), 2, "{full_look:?}");

        let (home, row) = (root.clone(), format!("toy={}", serde_json::json!({"url": repo, "readers": "team"})));
        let own = repo.clone();
        let ordered: fleetd_tasks::resident::lanefill::ReadingOwed = Arc::new(move |seat: &str|
            super::reading_owed(&home, &["toy".to_owned()], std::slice::from_ref(&row), &["gemini".to_owned(), "devin".to_owned()], seat, &own, true, 5000));
        for (sign, neon_free, reader, now) in [("c", 4, "neon-b", 1_800_300_000.0), ("d", 0, "devin-a", 1_800_400_000.0)] {
            let change = serde_json::json!({"commit": {"id": sign.repeat(40), "parents": [], "came_ms": 1000, "seat": "ann", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
            std::fs::write(&record, format!("{change}\n")).unwrap();
            let free = |n: i64| serde_json::json!({"headless_helpers": true, "cap": 4, "running": 4 - n, "free": n, "helpers": 0});
            let samples = [("devin-a".to_owned(), free(4)), ("neon-b".to_owned(), free(neon_free))].into_iter().collect();
            let got = nudge.reading(&ordered, &samples, &Default::default(), now, 300.0);
            assert_eq!(started.lock().unwrap().last().unwrap().0, reader, "{got:?}");
        }
        assert_eq!(started.lock().unwrap().len(), 4);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: stuck: helpers pile onto a hub that is already over its bars.
    /// Lane-fill's extra helpers wait on readings already held: a reading that holds answers whatever else did not read, and
    /// with none that holds, one that did not read is an error, never room.
    #[test]
    fn lanefill_hold_reads_the_held_stack_and_answers_a_hold_over_an_unread() {
        use fleetd_bones::stack_pass::look;
        let root = std::env::temp_dir().join(format!("g5-front-lanefill-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let now = 1_800_000_000.0;
        assert!(super::lanefill_hold(&root, "seat-l", now, None, None).is_err(), "nothing bound is not room");
        let held = look::Held::default();
        let roots = look::Roots { proc: root.join("proc"), sys: root.join("sys") };
        let cpus = roots.sys.join("devices/system/cpu");
        std::fs::create_dir_all(&roots.proc).unwrap();
        std::fs::create_dir_all(&cpus).unwrap();
        std::fs::write(roots.proc.join("loadavg"), "1.0 18.0 1.0 1/100 1\n").unwrap();
        std::fs::write(cpus.join("online"), "0-1\n").unwrap();
        let settings = look::LookSettings::load(&root).unwrap();
        let got = look::sample(&roots, &settings, None);
        fleetd_bones::clock::hold(&held).absorb(now, settings, got);
        let why = super::lanefill_hold(&root, "seat-l", now, Some(&held), None).unwrap().expect("load 9.0 a core is pressure");
        assert!(why.contains("load5 per core 9.00"), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_now() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    /// The same over both records: the native rows and the routed ones.
    fn read_tokens_for_records_at(
        tag: &str,
        now: f64,
        task_rows: &[serde_json::Value],
        routed_rows: &[serde_json::Value],
    ) -> (fleetd_bones::stack_pass::TokenSeat, fleetd_bones::stack_pass::LayerRow) {
        use fleetd_bones::stack_pass::{tokens_row, NeedsSettings};
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-reroute-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = root.join("state");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(global.join(".state/autoswitch.log"), "ok\n").unwrap();

        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut rec = json!({
            "v": 2,
            "seat": "seat-a",
            "harness": "codex-native",
            "config_home": "/fixture/acct-a",
        })
        .as_object()
        .cloned()
        .unwrap();
        fleetd_seats::record::put_map(&register, "seat-a", &mut rec).unwrap();
        std::fs::write(
            global.join(".state/wall-door.json"),
            json!({"seat-a": {"since": now - 910.0, "rest_at": now - 900.0, "until": now + 7200.0, "resumed": null, "released": null}}).to_string(),
        ).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        census.rows.push(Row {
            pid: 5001,
            ppid: 1,
            starttime: 12345,
            comm: "codex".into(),
            kind: Kind::Codex,
            cli: "codex",
            seat: Some("seat-a".into()),
            home: Some("/fixture/acct-a".into()),
            session: None,
            session_via: None,
            attribution: "env",
            family_env: None,
            session_shared: false,
            harness_pid: None,
            cwd: None,
            pane: None,
            leader: None,
            parent_pid: None,
            headless: false,
            child: false,
        });
        census.by_seat.insert("seat-a".into(), vec![5001]);

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            proc_root,
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );

        let lines = |rows: &[serde_json::Value]| rows.iter().map(|row| format!("{row}\n")).collect::<String>();
        std::fs::write(global.join("follow.jsonl"), lines(task_rows)).unwrap();
        std::fs::create_dir_all(root.join("fab/_global")).unwrap();
        std::fs::write(root.join("fab/_global/tasks.jsonl"), lines(routed_rows)).unwrap();
        std::fs::write(global.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();

        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats.stack_seats().unwrap(), &planner, &tasks, &setting, now).expect("tokens reading");
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        let seat = reading
            .seats
            .into_iter()
            .find(|s| s.seat == "seat-a")
            .expect("seat-a in tokens reading");
        let _ = std::fs::remove_dir_all(&root);
        (seat, judged)
    }

    // danger: lost-data: a wall with no stated end that reads as over strands the work behind it, and one login read as
    // another takes a walled account for a roomy one.
    #[test]
    fn a_login_and_a_wall_are_read_as_their_own_and_nothing_else() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_planner::{pools::Pool, settings::Settings};
        use serde_json::json;
        let s = Settings::empty();
        let bind = |rows: &[serde_json::Value], home: Option<&str>| super::token_binding_with_memo(rows, home, None, &s, &mut Default::default());
        let codex = |home: &str| json!({"cli": "codex", "home": home});
        assert_eq!(bind(&[codex("/fixture/second")], Some("/fixture/first")), Read::Known(super::TokenBinding::Account("second".to_owned())),
            "the running process beats the config home");
        for (rows, what) in [
            (vec![codex("/fixture/second"), codex("/fixture/first")], "two logins spending at once"),
            (vec![json!({})], "a process that names nothing"),
            (vec![json!({"cli": "claude", "provider": "proxy", "home": "/fixture/opaque"})], "a proxy home is no login"),
        ] {
            assert!(matches!(bind(&rows, None), Read::Unread(_)), "{what}");
        }

        let pool = |family: &str, member: &str, left: Option<f64>| Pool { family: family.into(), members: vec![member.into()],
            quota_known: true, remaining_pct: left, ..Pool::default() };
        let read = |account: &str, family: Option<&str>, pools: Vec<Pool>| super::token_pool_from_account(
            &Read::Known(account.to_owned()), family, None, &Ok(pools), &s, 1_000.0, None);
        let room = Read::Known(PoolState::Room);
        let (with_room, spent) = (pool("codex", "second", Some(42.0)), Pool { spent: true, ..pool("codex", "first", Some(0.0)) });
        assert_eq!(read("second", Some("codex"), vec![spent.clone(), with_room.clone()]), room, "another account's wall");
        assert!(matches!(read("second", Some("codex"), vec![spent]), Read::Unread(_)), "no pool of this account");
        assert!(matches!(read("second", Some("codex"), vec![with_room.clone(), with_room]), Read::Unread(_)), "two pools claim it");
        let login = "fixture@example.invalid";
        let mut folded = pool("claude", "opaque", Some(30.0));
        folded.room.insert("member_logins".into(), json!({(fleetd_planner::credhomes::login_digest(login)): "opaque"}));
        assert_eq!(read(login, Some("claude"), vec![folded.clone()]), room, "a folded login by its digest");
        assert!(matches!(read(login, Some("codex"), vec![folded]), Read::Unread(_)), "another family's login");

        // What proves a wall: never a missing number, never a floor under accounts that did not read.
        let mut p = Pool { measured_at: Some(100.0), reset_h: Some(1.0), ..pool("codex", "second", None) };
        let of = |p: &Pool| read("second", Some("codex"), vec![p.clone()]);
        assert!(matches!(of(&p), Read::Unread(_)));
        p.past_reset_unread.push(("other".into(), None));
        (p.remaining_pct, p.spent) = (Some(0.0), true);
        assert!(matches!(of(&p), Read::Unread(_)));
        p.past_reset_unread.clear();
        assert_eq!(of(&p), Read::Known(PoolState::Walled { since: None, until: Some(4_600.0) }));
        // A stated end counts only while it is ahead of now.
        p.reset_h = None;
        for (stated, until) in [(940.0, None), (1_000.0, None), (4_600.0, Some(4_600.0))] {
            p.room.insert("walled_until".into(), json!(stated));
            assert_eq!(super::pool_state_of(&p, 1_000.0), Read::Known(PoolState::Walled { since: None, until }), "{stated}");
        }

        let custom = Settings::from_doc(json!({"bones.seathealth.look_s": 120}).as_object().cloned().unwrap());
        let pools = Ok(vec![pool("codex", "second", Some(42.0))]);
        let walled = |until: Option<f64>| Read::Known(PoolState::Walled { since: Some(30.0), until });
        for (door, cfg, want) in [
            (json!({"since": 30.0, "until": 900.0, "resume_at": 930.0}), &s, room.clone()),
            (json!({"since": 30.0, "until": 939.0}), &s, room.clone()),
            (json!({"since": 30.0, "resume_at": 970.0}), &s, walled(Some(970.0))),
            (json!({"since": 30.0}), &s, walled(None)),
            (json!({"since": 30.0, "resume_at": 910.0}), &custom, walled(Some(910.0))),
            (json!({"since": 30.0, "resume_at": 879.0}), &custom, room.clone()),
        ] {
            let got = super::token_pool_from_account(&Read::Known("second".to_owned()), Some("codex"), door.as_object(), &pools, cfg, 1_000.0, None);
            assert_eq!(got, want, "{door}");
        }
    }

    /// Work on a walled seat counts as moved only on positive proof that another seat holds it now.
    #[test]
    fn a_walled_seats_work_is_moved_only_when_another_seat_holds_it() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::{json, Value};
        let now = test_now();
        let future = now + 3600.0;
        let row = |more: Value| {
            let mut row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": 1_796_000_000.0,
                "by": "lead", "owner": "seat-a"});
            for (k, v) in more.as_object().unwrap() {
                row[k] = v.clone();
            }
            row
        };
        let placed = |state: &str, seat: &str, until: Value| json!({"state": state, "seat": seat, "until": until});
        let held_by = |refs: Value, placed: Value| row(json!({"refs": refs, "placed": placed}));
        let moved = |state: &str| held_by(json!(["claimed:seat-b"]), placed(state, "seat-b", json!(future)));
        let claim = |by: &str, owner: &str, holder: &str| row(json!({"ev": "claim", "by": by, "owner": owner, "refs": [format!("claimed:{holder}")]}));
        let standdown = |until: f64| row(json!({"ev": "standdown", "standdown": {"reason": "waiting on hardware", "until": until}}));
        let released = |refs: Value| held_by(refs, json!({"seat": "seat-b", "until": future, "state": "released", "released": now - 10.0}));
        // None: the reading is unread, never "moved".
        let (stays, gone, unread) = (Some(false), Some(true), None::<bool>);
        let mut cases = vec![
            ("held only", vec![row(json!({"placed": {"state": "held", "seat": "seat-b"}})), row(json!({"id": "task/2", "placed": {"state": "held", "seat": null}}))], false, stays),
            ("placed and picked elsewhere", vec![moved("placed"), moved("picked")], true, gone),
            ("one moved, one unplaced", vec![moved("placed"), row(json!({"id": "task/2"}))], true, stays),
            ("placed on itself", vec![held_by(json!(["claimed:seat-a"]), placed("placed", "seat-a", json!(future)))], true, stays),
            ("own claim, any case", vec![claim("Seat-A", "Seat-A", "seat-a")], true, stays),
            ("another's claim", vec![claim("seat-b", "seat-a", "seat-b")], true, gone),
            ("claimed from another", vec![claim("seat-a", "lead", "seat-a")], true, stays),
            ("stood down", vec![standdown(future)], false, stays),
            ("stand-down over", vec![standdown(now - 60.0)], true, stays),
            ("blank claim", vec![row(json!({"refs": ["claimed:   "]}))], true, unread),
            ("blank seat", vec![held_by(json!(["claimed:   "]), placed("picked", "   ", json!(future)))], true, unread),
            ("no claim ref", vec![row(json!({"placed": placed("placed", "seat-b", json!(future))}))], true, unread),
            ("claim ref of a third", vec![held_by(json!(["claimed:seat-c"]), placed("picked", "seat-b", json!(future)))], true, unread),
            ("no until", vec![held_by(json!(["claimed:seat-b"]), placed("placed", "seat-b", Value::Null))], true, unread),
            ("until now", vec![held_by(json!(["claimed:seat-b"]), placed("placed", "seat-b", json!(now)))], true, unread),
            ("released", vec![released(json!([]))], true, unread),
            ("released, ref left", vec![released(json!(["claimed:seat-b"]))], true, unread),
        ];
        cases.push(("routed rows alone", Vec::new(), true, stays));
        for (tag, rows, work, rerouted) in cases {
            let routed = [json!({"id": "proj/71", "status": "in_progress", "owner": "seat-a", "priority": "P0", "title": "routed"})];
            let routed = if rows.is_empty() { &routed[..] } else { &[] };
            let (seat, judged) = read_tokens_for_records_at(&tag.replace([' ', ','], "-"), now, &rows, routed);
            assert_eq!(seat.has_work, Read::Known(work), "{tag}: {seat:?}");
            match rerouted {
                Some(want) => assert_eq!(seat.rerouted, Read::Known(want), "{tag}: {seat:?}"),
                None => assert!(matches!(seat.rerouted, Read::Unread(_)), "{tag}: {seat:?}"),
            }
            let state = match (work, rerouted) {
                (_, None) => LayerState::Unmeasured,
                (true, Some(false)) => LayerState::Broken,
                _ => LayerState::Ok,
            };
            assert_eq!(judged.state, state, "{tag}: {judged:?}");
        }
    }

    fn write_tokens_pool_fixture(
        root: &Path,
        now: f64,
        alpha_email: &str,
        max_email: &str,
        with_agy_usage: bool,
    ) {
        use serde_json::json;

        let global = root.join("_global");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("state/seats")).unwrap();
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(global.join(".state/autoswitch.log"), "ok\n").unwrap();

        let alpha_key = format!("m-{}", fleetd_planner::credhomes::login_digest(alpha_email));
        let max_key = format!("m-{}", fleetd_planner::credhomes::login_digest(max_email));
        let codex_digest = fleetd_planner::credhomes::login_digest("codex-member@example.invalid");

        let even_pace = json!({
            "ts": now,
            "fresh_until": now + 3600.0,
            "pools": [
                {
                    "name": "alpha-claude-team",
                    "family": "anthropic",
                    "scope": "detail",
                    "homed": true,
                    "project": "project-alpha",
                    "state": "AHEAD",
                    "quota_known": true,
                    "remaining_pct": 17.0,
                    "capacity_pct": 100.0,
                    "ts": now,
                    "members": ["a…@example.invalid"],
                    "member_logins": {},
                    "unit_basis": {"window_h": 168.0, "sizes": [[alpha_key, 1.0]]},
                    "fold": {
                        "room": {"pct": 17.0, "of_pct": 100.0, "unread": []},
                        "accounts": [{"key": alpha_key, "label": "a…@example.invalid"}],
                        "next_reset": {"at": now + 86400.0}
                    }
                },
                {
                    "name": "claude max pool",
                    "family": "anthropic",
                    "scope": "shared",
                    "state": "ON PACE",
                    "quota_known": true,
                    "remaining_pct": 40.0,
                    "capacity_pct": 100.0,
                    "ts": now,
                    "members": ["m…@example.invalid"],
                    "member_logins": {},
                    "unit_basis": {"window_h": 168.0, "sizes": [[max_key, 1.0]]},
                    "fold": {
                        "room": {"pct": 40.0, "of_pct": 100.0, "unread": []},
                        "accounts": [{"key": max_key, "label": "m…@example.invalid"}],
                        "next_reset": {"at": now + 86400.0}
                    }
                },
                {
                    "name": "codex free",
                    "family": "codex",
                    "scope": "detail",
                    "state": "UNKNOWN",
                    "quota_known": false,
                    "why": "quota UNKNOWN",
                    "ts": now,
                    "members": ["f…@example.invalid"],
                    "member_logins": {}
                },
                {
                    "name": "codex pool",
                    "family": "codex",
                    "scope": "shared",
                    "state": "AHEAD",
                    "quota_known": true,
                    "remaining_pct": 63.4,
                    "capacity_pct": 100.0,
                    "ts": now,
                    "members": ["c…@example.invalid"],
                    "member_logins": {(codex_digest): "opaque-codex-member"},
                    "fold": {
                        "room": {"pct": 63.4, "of_pct": 100.0, "unread": []},
                        "accounts": [{"key": "opaque-codex-member", "label": "c…@example.invalid"}],
                        "next_reset": {"at": now + 86400.0}
                    }
                },
                {
                    "name": "devin pool, Devin's status API reads plan Pro",
                    "family": "devin",
                    "scope": "shared",
                    "meter": "paid",
                    "meter_models": ["swe-2-1-medium", "swe-2-flash"],
                    "drawn_by": ["other-devin-paid"],
                    "state": "UNKNOWN",
                    "quota_known": true,
                    "remaining_pct": 0.0,
                    "capacity_pct": 100.0,
                    "walled_until": now + 86400.0,
                    "ts": now,
                    "members": ["devin 81f91c4d"],
                    "member_logins": {},
                    "fold": {
                        "room": {"pct": 0.0, "of_pct": 100.0, "unread": []},
                        "accounts": [{"key": "81f91c4d", "label": "devin 81f91c4d"}],
                        "next_reset": {"at": now + 86400.0}
                    }
                },
                {
                    "name": "devin pool, Devin's status API reads plan Pro (free-limit meter)",
                    "family": "devin",
                    "scope": "shared",
                    "meter": "free",
                    "meter_models": ["swe-2-1-medium", "swe-2-flash"],
                    "drawn_by": ["other-devin-free"],
                    "state": "ON PACE",
                    "quota_known": true,
                    "remaining_pct": 100.0,
                    "capacity_pct": 100.0,
                    "ts": now,
                    "members": ["devin 81f91c4d free-limit"],
                    "member_logins": {},
                    "fold": {
                        "room": {"pct": 100.0, "of_pct": 100.0, "unread": []},
                        "accounts": [{"key": "81f91c4d:free-limit", "label": "devin 81f91c4d free-limit"}],
                        "next_reset": {"at": now + 86400.0}
                    }
                },
                {
                    "name": "deepseek pool",
                    "family": "deepseek",
                    "scope": "shared",
                    "state": "UNKNOWN",
                    "quota_known": false,
                    "why": "pane host status unavailable",
                    "ts": now,
                    "members": []
                }
            ]
        });
        std::fs::write(global.join(".state/even-pace.json"), even_pace.to_string()).unwrap();

        if with_agy_usage {
            let agy_usage = json!({
                "v": 1,
                "source": "orca",
                "active_account_id": "22222222-2222-2222-2222-222222222222",
                "at": now - 30.0,
                "bucket": "gemini-weekly",
                "accounts": [
                    {
                        "name": "acct1",
                        "account_id": "11111111-1111-1111-1111-111111111111",
                        "ambient": false,
                        "group": "Gemini Models",
                        "read_at": now - 30.0,
                        "remaining": 0.0,
                        "resets_at": now + 86400.0
                    },
                    {
                        "name": "acct2",
                        "account_id": "22222222-2222-2222-2222-222222222222",
                        "ambient": true,
                        "group": "Gemini Models",
                        "read_at": now - 30.0,
                        "remaining": 0.67,
                        "resets_at": now + 400000.0
                    }
                ]
            });
            std::fs::write(global.join(".state/agy-usage.json"), agy_usage.to_string()).unwrap();
        }
    }

    fn make_census_row(
        pid: i32,
        seat: &str,
        kind: fleetd_seats::census::Kind,
        cli: &'static str,
        home: Option<String>,
    ) -> fleetd_seats::census::Row {
        fleetd_seats::census::Row {
            pid,
            ppid: 1,
            starttime: 12345 + pid as u64,
            comm: cli.into(),
            kind,
            cli,
            seat: Some(seat.into()),
            home,
            session: None,
            session_via: None,
            attribution: "env",
            family_env: None,
            session_shared: false,
            harness_pid: None,
            cwd: None,
            pane: None,
            leader: None,
            parent_pid: None,
            headless: false,
            child: false,
        }
    }

    #[test]
    fn each_seat_is_read_from_the_meter_of_the_login_it_spends() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!("fleet-front-tokens-meters-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (alpha, max) = ("alpha-fixture@example.invalid", "max-fixture@example.invalid");
        write_tokens_pool_fixture(&root, now, alpha, max, true);
        let (global, state_root) = (root.join("_global"), root.join("state"));
        let home = |name: &str, body: serde_json::Value| {
            let dir = root.join("homes").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".claude.json"), body.to_string()).unwrap();
            dir.to_string_lossy().into_owned()
        };
        let login = |email: &str| json!({"oauthAccount": {"emailAddress": email}});
        let alpha_home = home("alpha", login(alpha));
        // A proxy home that carries a Claude login all the same: a proxy seat spends at its provider.
        let proxy = home("proxy", login(alpha));
        std::fs::create_dir_all(global.join("token-board")).unwrap();
        std::fs::write(global.join("token-board/tier-table.json"), json!({"meters": [
            {"match": {"seat": "local-free"}, "tier": "always-on", "why": "local", "source": "owner"},
            {"match": {"seat": "local-parked"}, "tier": "always-on", "why": "local", "source": "owner"},
        ]}).to_string()).unwrap();
        std::fs::write(global.join(".state/wall-door.json"),
            json!({"local-parked": {"since": now - 60.0, "resumed": null, "released": null}}).to_string()).unwrap();
        std::fs::write(global.join(".state/usage-stated.jsonl"), format!("{}\n", json!({"v": 1, "family": "codex",
            "account": "stated-wall", "window": "weekly", "used_pct": 100.0, "resets_at": now + 3600.0, "read_at": now - 60.0,
            "source": "programmatic", "by": "vendorread", "seats": ["stated-wall"]}))).unwrap();

        let native = |home: &str| json!({"family": "claude", "harness": "claude-native", "config_home": home});
        let proxied = |family: &str| json!({"family": family, "harness": "claude-proxy", "config_home": proxy});
        let devin = |model: &str| json!({"family": "devin", "harness": "vendor-cli", "cli": "devin", "model": model,
            // A pool name left from before a model switch must not hide the wall of the meter it draws now.
            "pool": "devin pool, Devin's status API reads plan Pro (free-limit meter)", "config_home": "/fixture/devin-cli/config"});
        let (claude_seat, vendor) = ("claude", "vendor");
        let seats: Vec<(&str, serde_json::Value, &'static str, Option<String>)> = vec![
            ("alpha-native", native(&alpha_home), claude_seat, Some(alpha_home.clone())),
            ("max-native", native(&home("max", login(max))), claude_seat, Some(home("max", login(max)))),
            ("no-login", native(&home("bare", json!({}))), claude_seat, Some(home("bare", json!({})))),
            ("outsider", native(&home("out", login("nobody@example.invalid"))), claude_seat, Some(home("out", login("nobody@example.invalid")))),
            ("proxy-codex", proxied("codex"), claude_seat, Some(proxy.clone())),
            ("proxy-deepseek", proxied("deepseek"), claude_seat, Some(proxy.clone())),
            ("proxy-savant", proxied("savant"), claude_seat, Some(proxy.clone())),
            ("proxy-unknown", json!({"harness": "claude-proxy", "config_home": proxy}), claude_seat, Some(proxy.clone())),
            ("stated-wall", proxied("codex"), claude_seat, Some(proxy.clone())),
            ("local-free", proxied("qwen4"), claude_seat, Some(proxy.clone())),
            ("local-parked", proxied("qwen4"), claude_seat, Some(proxy.clone())),
            ("devin-free", devin("devin/swe-2-flash"), vendor, None),
            ("devin-paid", devin("devin/deepseek-v4.1-flash-1214"), vendor, None),
            ("seat-agy", json!({"family": "gemini-agy", "harness": "vendor-cli", "model": "gemini-4-neon-high",
                "agent_cmd": "/usr/local/bin/agy --model gemini-4-neon-high"}), vendor, None),
            ("broken-record", native(&alpha_home), claude_seat, Some(alpha_home.clone())),
        ];
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        let mut running = |pid: i32, seat: &str, cli: &'static str, home: Option<String>| {
            let kind = if cli == "claude" { Kind::Anthropic } else { Kind::Vendor };
            let mut row = make_census_row(pid, seat, kind, cli, home);
            row.family_env = (seat == "no-login").then(|| "claude".into());
            census.rows.push(row);
            census.by_seat.insert(seat.into(), vec![pid]);
        };
        for (i, (seat, record, kind, home)) in seats.iter().enumerate() {
            let mut rec = record.as_object().cloned().unwrap();
            rec.insert("v".into(), json!(2));
            rec.insert("seat".into(), json!(seat));
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
            running(6000 + i as i32, seat, kind, home.clone());
        }
        // A process the register never named is no seat; a registered seat whose record does not read stays judged.
        running(6999, "stray", claude_seat, Some(alpha_home.clone()));
        let broken = state_root.join("seats/broken-record.json");
        std::fs::remove_file(&broken).unwrap();
        std::fs::create_dir(&broken).unwrap();

        let duty = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let tasks = fleetd_tasks::Tasks::open(&global);
        let setting = super::residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None)));
        let read = || super::read_tokens_reading(&global, &duty.stack_seats().unwrap(), &fleetd_planner::Planner::new(&global), &tasks, &setting, now).unwrap();
        let reading = read();
        let seat = |name: &str| reading.seats.iter().find(|s| s.seat == name).unwrap_or_else(|| panic!("{name}: {:?}", reading.seats));

        let room = Read::Known(PoolState::Room);
        let walled = |since, until| Read::Known(PoolState::Walled { since, until });
        for (name, account) in [("alpha-native", alpha), ("max-native", max), ("seat-agy", "acct2")] {
            assert_eq!(seat(name).account, Read::Known(fleetd_planner::credhomes::login_digest(account)), "{:?}", seat(name));
        }
        for (name, pool) in [
            ("alpha-native", room.clone()),
            ("max-native", room.clone()),
            ("seat-agy", room.clone()),
            ("proxy-codex", room.clone()),
            ("devin-free", room.clone()),
            ("local-free", room.clone()),
            ("stated-wall", walled(None, Some(now + 3600.0))),
            ("local-parked", walled(Some(now - 60.0), None)),
        ] {
            assert_eq!(seat(name).pool, pool, "{:?}", seat(name));
        }
        assert!(matches!(seat("devin-paid").pool, Read::Known(PoolState::Walled { since: None, until: Some(u) }) if (u - now - 86400.0).abs() < 60.0),
            "{:?}", seat("devin-paid"));
        for name in ["outsider", "proxy-deepseek", "proxy-savant"] {
            assert!(matches!(seat(name).pool, Read::Unread(_)), "{:?}", seat(name));
        }
        for name in ["no-login", "proxy-unknown"] {
            assert!(matches!(seat(name).account, Read::Unread(_)), "{:?}", seat(name));
        }
        assert!(reading.seats.iter().all(|s| s.seat != "stray"), "{:?}", reading.seats);
        seat("broken-record");

        // With no record of the agy accounts its room is unread, never room.
        std::fs::remove_file(global.join(".state/agy-usage.json")).unwrap();
        let agy = read().seats.into_iter().find(|s| s.seat == "seat-agy").unwrap();
        assert!(matches!(agy.pool, Read::Unread(_)) || matches!(agy.account, Read::Unread(_)), "{agy:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn comms_reads_a_deaf_seat_as_deaf_and_only_a_standing_wall_exempts() {
        use fleetd_bones::stack_pass::{comms_row, LayerState, NeedsSettings, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = 1_797_200_000.0;
        let root = std::env::temp_dir().join(format!("fleet-front-comms-l7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root, proc_root) = (root.join("_global"), root.join("state"), root.join("proc"));
        let chat_dir = global.join("chat");
        for d in [global.join("seats"), global.join(".state"), state_root.join("seats"), chat_dir.clone(), proc_root.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, harness) in [("healthy-seat", "vendor-cli"), ("rest-seat", "claude"), ("deaf-seat", "claude"), ("broken-seat", "claude")] {
            let mut rec = json!({"v": 2, "seat": seat, "harness": harness, "ts": "2026-12-10T00:00:00Z"}).as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }
        // A registered seat whose record no longer reads is still judged; only a process nobody registered is skipped.
        let broken = state_root.join("seats/broken-seat.json");
        std::fs::remove_file(&broken).unwrap();
        std::fs::create_dir(&broken).unwrap();
        fleetd_seats::wake::rest::mark(&global, "rest-seat", "owner paused", "owner", "owner", Some(now + 3600.0), now).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat) in [(6001, "healthy-seat"), (6002, "rest-seat"), (6003, "deaf-seat"), (6004, "stray-demo"), (6005, "broken-seat")] {
            let row = make_census_row(pid, seat, Kind::Codex, "codex", Some("/fixture/acct".into()));
            // The beacon reader keeps a held census only while its processes stand in /proc.
            let dir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("stat"), format!("{pid} (codex) S 1 {pid} {pid} {} {}\n", ["0"; 15].join(" "), row.starttime)).unwrap();
            census.rows.push(row);
            census.by_seat.insert(seat.into(), vec![pid]);
        }
        let seats = Arc::new(
            fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone())).with_runtime(
                proc_root.clone(),
                Arc::new(move |_| census.clone()),
                Arc::new(|| Ok(Vec::new())),
            ),
        );
        let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(Arc::clone(&seats), &global, &state_root, &proc_root));
        let chat = Arc::new(
            fleetd_chat::ChatDuty::new(&chat_dir, &global)
                .with_settings_root(&global)
                .with_census(Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>, &proc_root),
        );
        chat.store().ensure_dirs().unwrap();
        let roster: serde_json::Map<_, _> = ["healthy-seat", "rest-seat", "deaf-seat", "peer-seat"].into_iter()
            .map(|s| (s.to_owned(), json!({"last_seen": 1_797_150_000.0}))).collect();
        std::fs::write(chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
        // Old rows that are owed by nobody: service notices, a seen mention and a closed meld.
        let say = |id: &str, from: &str, text: &str| format!("{}\n", json!({"id": id, "from": from, "ts": "2026-12-10T00:00:00Z", "text": text}));
        std::fs::write(chat.store().room_path("main"), [
            say("svc-1", "bones", "@healthy-seat [ACT] service notice"),
            say("seen-plain", "peer-seat", "@healthy-seat thanks for the update"),
            say("meld-done", "peer-seat", "@healthy-seat MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"),
        ].concat()).unwrap();

        let beacons = chat.beacon_reader(Arc::clone(&census_reads));
        let got = super::read_comms_seats(&seats.stack_seats().unwrap(), &seats, &beacons, &chat, now).expect("read_comms_seats");
        let seat = |name: &str| got.iter().find(|s| s.seat == name).unwrap_or_else(|| panic!("{name}: {got:?}")).clone();
        assert!(got.iter().all(|s| s.seat != "stray-demo"), "{got:?}");
        seat("broken-seat");
        let (healthy, resting, deaf) = (seat("healthy-seat"), seat("rest-seat"), seat("deaf-seat"));
        assert_eq!(healthy.owed, Read::Known(None), "{healthy:?}");
        assert_eq!(resting.wake, Read::Known("RESTING".into()), "{resting:?}");
        assert_eq!(deaf.wake, Read::Known("DEAF".into()), "{deaf:?}");
        let judged = |seats: &[_]| comms_row(seats, &NeedsSettings::default(), now).state;
        assert_eq!(judged(&[healthy.clone(), resting.clone()]), LayerState::Ok);
        assert_eq!(judged(&[healthy, resting, deaf]), LayerState::Broken);

        for (entry, until) in [
            (json!({"until": now + 60.0, "resumed": null, "released": null}), Some(now + 60.0)),
            (json!({"until": now + 604_800.0, "resumed": now - 3600.0, "released": null}), Some(now - 3600.0)),
            (json!({"until": now - 600.0, "resumed": now - 595.0, "released": null}), Some(now - 600.0)),
            (json!({"until": now + 86_400.0, "resumed": null, "released": now - 10.0}), None),
        ] {
            std::fs::write(global.join(".state/wall-door.json"), json!({"healthy-seat": entry}).to_string()).unwrap();
            let got = super::read_comms_seats(&seats.stack_seats().unwrap(), &seats, &beacons, &chat, now).unwrap();
            assert_eq!(got.iter().find(|s| s.seat == "healthy-seat").unwrap().walled_until, until, "{entry}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bound_hook_compact_captures_manifest_for_claude_seat_by_default_in_custom_state_root() {
        use fleetd_infra::duty::{Call as DutyCall, Roster};
        use std::time::{Duration, Instant};

        struct EmptyRoster;
        impl Roster for EmptyRoster {
            fn known(&self, _name: &str) -> Option<bool> {
                None
            }
        }

        let root = std::env::temp_dir().join(format!(
            "fleet-front-bound-compact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let state_root = root.join("custom-state");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            state_root.join("seats/heron.json"),
            serde_json::json!({"seat": "heron", "harness": "claude-native"}).to_string(),
        )
        .unwrap();
        let session = "s-front-default-compact";
        let transcript = root.join(format!("{session}.jsonl"));
        let line = serde_json::json!({
            "type": "user",
            "turnOrigin": "human",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "sessionId": session,
            "promptId": "p1",
            "uuid": "u1",
            "timestamp": "2026-12-06T08:00:00.000Z",
            "isSidechain": false,
            "message": {"role": "user", "content": "front bound compact owner directive"}
        });
        std::fs::write(&transcript, format!("{line}\n")).unwrap();

        let duties = super::duties_at_kernel_if(&global, &state_root, &chat_dir, false).unwrap();
        let seats = duties
            .iter()
            .find(|d| d.number() == 2)
            .expect("seats duty (duty 2) composed");
        let payload = serde_json::json!({
            "hook_event_name": "PreCompact",
            "session_id": session,
            "transcript_path": transcript.to_string_lossy(),
            "cwd": root.to_string_lossy(),
            "trigger": "auto"
        });
        let req = serde_json::json!({
            "words": ["handoff", "check", "--hook-json"],
            "stdin": payload.to_string(),
            "cwd": root.to_string_lossy()
        });
        let caller = serde_json::json!({"name": "heron", "session_id": session});
        let ans = seats
            .call(&DutyCall {
                op: "cli.run",
                request: req.as_object().unwrap(),
                caller: Some(&caller),
                roster: &EmptyRoster,
                deadline: Instant::now() + Duration::from_secs(30),
            })
            .expect("handoff check --hook-json answers");
        let lines = ans
            .get("lines")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let manifest_path = global
            .join(".state/powercompact")
            .join(format!("{session}.manifest.json"));
        let manifest = std::fs::read_to_string(&manifest_path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            lines.contains("[fleet power-compact steering]"),
            "bound hook_compact must return power-compact steering for a Claude seat in custom state_root without optin-seats.json; got lines={lines:?}, ans={ans}"
        );
        assert!(
            manifest.contains("front bound compact owner directive"),
            "bound hook_compact must settle a manifest for a Claude seat in custom state_root without optin-seats.json; manifest={manifest:?}"
        );
    }

    /// `fleet seat helpers`' reader, exercised through the one the front binds (`super::helper_lines`, the closure
    /// `seats_duty` hands to `with_helper_lines`) over a real config home: Claude keeps the transcript at
    /// `projects/<project-slug>/<session>.jsonl`, so a seat whose session lives in a project folder lists its running
    /// helpers. A seat whose config home holds no transcript at all is UNKNOWN, never a confident zero.
    #[test]
    fn the_bound_helper_lines_reader_finds_the_transcript_under_its_project_folder() {
        let root = std::env::temp_dir().join(format!("fleet-helper-lines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, home) = (root.join("fleet/_global"), root.join("home"));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let session = format!("helper-lines-{}", std::process::id());
        let project = home.join("projects/-work-checkout-a");
        let subs = project.join(&session).join("subagents");
        std::fs::create_dir_all(&subs).unwrap();
        std::fs::write(project.join(format!("{session}.jsonl")), "{}\n").unwrap();
        let stamp = fleetd_infra::time::UtcTimestamp::now().expect("the clock reads").format_utc_seconds();
        std::fs::write(subs.join("agent-worker.jsonl"), format!("{}\n", serde_json::json!({
            "type": "assistant", "timestamp": stamp,
            "message": {"stop_reason": "tool_use", "content": [
                {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"description": "check the log", "command": "tail -f out.log"}}]}})))
            .unwrap();

        let reader = super::helper_lines(&global);
        let record = |s: &str| serde_json::json!({"session": s, "config_home": home.to_string_lossy()}).as_object().unwrap().clone();
        let none = std::path::Path::new("/proc");
        let lines = reader(&record(&session), &[], none).expect("the transcript is under a project folder, so the walk reads");
        assert_eq!(lines.len(), 1, "the running helper of {session} must be listed, not walked past: {lines:?}");
        assert_eq!(lines[0]["act"], serde_json::json!("check the log"), "{lines:?}");

        // The same reader on a config home that holds no transcript: UNKNOWN, never an empty list read as zero.
        let why = reader(&record(&format!("no-such-{session}")), &[], none).expect_err("a seat with no transcript is UNKNOWN, never a confident zero");
        assert!(why.contains("no session transcript"), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overdue_task_owner_ignores_unowned_placeholder_and_gone_seats() {
        use fleetd_store::settings::off_census::{CensusReading, CensusRow, Judged};
        use std::sync::Arc;
        let root = std::env::temp_dir().join(format!("fleet-overdue-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"seats.integrator_seat":"fallback-lead"}"#,
        )
        .unwrap();
        // Roster holds live-seat only; gone-seat is absent from both .roster.json and seats/.
        std::fs::write(
            chat_dir.join(".roster.json"),
            serde_json::json!({"live-seat": {}}).to_string(),
        )
        .unwrap();
        let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new())
            .unwrap()
            .ledger;
        let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
        let _held = ledger.lock().unwrap();
        for (id, owner) in [
            ("task/101", "UNOWNED"),
            ("task/102", "-"),
            ("task/103", "gone-seat"),
            ("task/104", "live-seat"),
            ("task/105", ""),
        ] {
            let row = serde_json::json!({
                "id": id,
                "kind": "task",
                "state": "open",
                "title": format!("flip {id}"),
                "owner": owner,
                "priority": "P2",
                "created": 100.0,
                "project": "fleet",
            });
            ledger.append(row.as_object().unwrap()).unwrap();
        }
        drop(_held);
        let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &root).with_settings_root(&root));
        let seats = Arc::new(fleetd_seats::SeatsDuty::new(&root, &root, Some(chat_dir.clone())));
        let owner = super::overdue_task_owner(&tasks, &chat, &seats);

        assert_eq!(owner("task/104").as_deref(), Some("live-seat"), "live roster seat must be kept");
        assert_eq!(owner("task/101"), None, "UNOWNED placeholder must fall through");
        assert_eq!(owner("task/102"), None, "dash placeholder must fall through");
        assert_eq!(owner("task/103"), None, "gone seat not on roster must fall through");
        assert_eq!(owner("task/105"), None, "empty native owner (union UNOWNED) must fall through");

        // End-to-end through readiness::Meter: UNOWNED and gone-seat fall through to fallback-lead.
        let setting = super::residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
        let meter = super::readiness::Meter::new(&root, &root, None, setting, super::readiness::Sample::default())
            .with_task_owner(owner);
        let census = CensusReading {
            switches: 3,
            off: 3,
            judged: Judged::BuildsFleet,
            readiness: vec![],
            live: vec![],
            overdue: vec![
                CensusRow {
                    product: "fleet".into(),
                    key: "demo.unowned".into(),
                    why: "deliberate since 2026-12-19 (task/101)".into(),
                    flip_row: "task/101".into(),
                    due: "2026-12-19".into(),
                },
                CensusRow {
                    product: "fleet".into(),
                    key: "demo.gone".into(),
                    why: "deliberate since 2026-12-19 (task/103)".into(),
                    flip_row: "task/103".into(),
                    due: "2026-12-19".into(),
                },
                CensusRow {
                    product: "fleet".into(),
                    key: "demo.live".into(),
                    why: "deliberate since 2026-12-19 (task/104)".into(),
                    flip_row: "task/104".into(),
                    due: "2026-12-19".into(),
                },
            ],
            engine: vec![],
            source: "test".into(),
            tree: "test".into(),
        };
        let reading = meter.read(&census, 1_798_588_800.0);
        let author_of = |subj: &str| {
            reading
                .breaches
                .values()
                .find(|p| p.subject == subj)
                .and_then(|p| p.author.as_deref())
                .map(str::to_owned)
        };
        assert_eq!(author_of("overdue: fleet demo.unowned").as_deref(), Some("fallback-lead"));
        assert_eq!(author_of("overdue: fleet demo.gone").as_deref(), Some("fallback-lead"));
        assert_eq!(author_of("overdue: fleet demo.live").as_deref(), Some("live-seat"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn engine_off_names_no_engine_switch_and_a_file_that_still_names_one_reads() {
        let root = std::env::temp_dir().join(format!(
            "fleet-front-engine-off-17510-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let land = root.join(fleetd_land::lands::FOLDER);
        let state = root.join(".state");
        std::fs::create_dir_all(&land).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"land.next.projects": ["alpha={\"trunk\":\"main\"}", "beta={\"trunk\":\"main\"}", "gamma={\"trunk\":\"main\"}"]}"#,
        )
        .unwrap();
        for proj in ["alpha", "beta", "gamma"] {
            std::fs::write(
                land.join(format!("{proj}.json")),
                r#"{"engine": {"behind": {"cores": 12}}, "door": {"check_ms": 60000}, "rooms": {"runner": "rooms"}}"#,
            )
            .unwrap();
        }
        // Seed legacy per-project timestamps from 2 days ago to ensure migration keeps earliest `since`.
        let now = 1_798_600_000.0;
        let earlier = (now as i64) - 2 * 86_400;
        let legacy_dates = serde_json::json!({
            "rows": {
                "alpha behind.apart_ms": earlier,
                "alpha rooms.follow": earlier,
                "beta rooms.follow": earlier + 3600,
                "gamma rooms.prewarm": earlier,
            }
        });
        std::fs::write(state.join("engine-off-dates.json"), legacy_dates.to_string()).unwrap();

        let setting = super::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&root, None)));
        let rows = super::engine_off(&root, &setting, now);
        assert!(rows.is_empty(), "the engine names no default-off switch: {rows:?}");

        // A settings file that still names a retired switch, and an off.json that still names one, read as before
        // and never stop the engine: the census still names nothing.
        std::fs::write(
            land.join("alpha.json"),
            r#"{"engine": {"behind": {"cores": 12}}, "rooms": {"runner": "rooms", "follow": {"lowest": 1, "highest": 2}, "prewarm": true}}"#,
        )
        .unwrap();
        std::fs::write(
            land.join("off.json"),
            r#"{"rooms.follow": "rooms pinned 1 per box", "rooms.prewarm": "off to avoid idle core burn"}"#,
        )
        .unwrap();
        let after = super::engine_off(&root, &setting, now);
        assert!(after.is_empty(), "a file that still names rooms.follow or rooms.prewarm reads and names no switch: {after:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
