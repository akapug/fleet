//! Duty 1: daemon front, protocol, router.

#![deny(unsafe_code)]

pub use fleetd_infra::accept;

// A unit test that a sibling thread's fork would race runs alone in a child copy of this binary (rust/testsupport/alone.rs);
// declared first so its `alone!()` macro is in scope for every module below.
#[cfg(test)]
#[macro_use]
#[path = "../../../testsupport/alone.rs"]
mod alone;
pub mod auth;
pub mod brief;
mod chatkeep;
mod chatseam;
pub mod land_autoland;
pub mod landfab;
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
pub mod fixedtext;
mod frictionpass;
pub mod goallowance;
pub mod handover;
pub mod harness;
pub mod heap;
pub mod indexcap;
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
mod projects;
pub mod proxyusage;
pub mod recorder;
pub mod rename_seams;
pub mod residentpasses;
pub mod routes;
pub mod server;
pub mod sessioncat;
mod sharedff;
pub mod settings;
pub mod startlog;
pub mod tick;
pub mod undo;
pub mod utilization;
pub mod watchdog;
mod verbs;
pub mod wire;
pub mod words;

use fleetd_actuators::notify_cli::{self, Host, PhoneOutcome};
use fleetd_infra::duty::{CliAnswer, Duty};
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

pub struct AutoswitchSeams {
    pub seats: Arc<fleetd_seats::SeatsDuty>,
    chat: Option<(landtell::Say, residentpasses::Setting)>,
    owner_push: Option<NotifyPush>,
    orca_agy: bool,
}

impl AutoswitchSeams {
    /// Duty 2's doors alone: the lead, chat rows, and owner page stay unbound.
    pub fn new(seats: Arc<fleetd_seats::SeatsDuty>) -> Self {
        AutoswitchSeams { seats, chat: None, owner_push: None, orca_agy: false }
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
    fleetd_planner::agymeter::exec_bounded(argv, &[], cwd, timeout_s)
}

pub struct FamilyRestDoor {
    pub seats: Arc<fleetd_seats::SeatsDuty>,
}

impl fleetd_planner::familylanes::RestDoor for FamilyRestDoor {
    fn rest(&self, seat: &str, because: &str) -> Result<(), String> {
        use fleetd_planner::familylanes::{REST_BY, REST_ROLE};
        self.seats.rest_mark(seat, because, REST_BY, REST_ROLE, None, epoch_now())?;
        let _ = self.seats.at_rest_pressed(seat, false, "the family rest");
        Ok(())
    }

    fn end(&self, seat: &str, because: &str) -> Result<(), String> {
        use fleetd_planner::familylanes::{REST_BY, REST_ROLE};
        self.seats.rest_end(seat, REST_BY, REST_ROLE, Some(because), epoch_now()).map(|_| ())
    }

    fn busy(&self, seat: &str) -> Option<String> {
        match fleetd_seats::atrest::turn_state(&self.seats, seat, epoch_now()) {
            (Some("stopped" | "IDLE" | "ERRORED"), _) => None,
            (Some("BUSY"), why) => Some(format!("mid-turn: {why}")),
            (_, why) => Some(why),
        }
    }

    fn relaunch(&self, seat: &str) -> Result<(), String> {
        let (answer, _) = self.seats.relaunch_as_kernel(fleetd_planner::familylanes::REST_BY, &[seat.to_owned()]);
        if answer.rc == 0 {
            return Ok(());
        }
        let said = answer.lines.iter().chain(&answer.notes).rfind(|l| !l.trim().is_empty());
        Err(said.map_or("no output", |l| l.as_str()).chars().take(400).collect())
    }
}

pub const AUTOSWITCH_BY: &str = "fleet-autoswitch";

fn epoch_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn record_map(record: &serde_json::Value) -> Result<&serde_json::Map<String, serde_json::Value>, String> {
    record.as_object().ok_or_else(|| "the record is not an object".to_owned())
}

impl fleetd_planner::autoswitch::Seams for AutoswitchSeams {
    fn host_accounts(&self) -> Result<Vec<fleetd_planner::autoswitch::HostAccount>, String> {
        let rows = self.seats.host_claude_accounts().map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(|a| fleetd_planner::autoswitch::HostAccount { id: a.id, email: a.email.unwrap_or_default(), home: a.home.unwrap_or_default() }).collect())
    }

    fn host_exposure(&self) -> Result<Option<String>, String> {
        self.seats.host_switch_exposure().map_err(|e| e.to_string())
    }

    fn host_select(&self, id: &str) -> Result<(), String> {
        self.seats.host_select_claude(id, None, None).map(|_| ()).map_err(|e| e.to_string())
    }

    /// One census walk; an unread proc listing is UNKNOWN, while a partial per-pid walk still returns the observed rows
    /// for positive evidence (refusal reads, live dialogs). Absence proofs use [`Self::census_with_gap`].
    fn census(&self) -> Result<Vec<fleetd_planner::autoswitch::Proc>, String> {
        self.census_with_gap().map(|(rows, _)| rows)
    }

    fn census_with_gap(&self) -> Result<(Vec<fleetd_planner::autoswitch::Proc>, Option<String>), String> {
        let census = self.seats.walk_census();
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
        let (verdict, facts) = self.seats.verdict(seat)?;
        Ok((verdict.state == fleetd_seats::state::WORKING)
            .then(|| facts.details.get("turn").cloned().unwrap_or_else(|| "its turn is mid".to_owned())))
    }

    fn agy_live(&self, seat: &str, record: &serde_json::Value) -> Result<Option<(String, String)>, String> {
        self.seats.agy_live(seat, record_map(record)?)
    }

    fn put_record(&self, seat: &str, was: &serde_json::Value, now: &serde_json::Value) -> Result<(), String> {
        self.seats.put_record_if(seat, record_map(was)?, record_map(now)?)
    }

    fn relaunch(&self, seat: &str, ask: &fleetd_planner::autoswitch::Relaunch) -> Result<fleetd_planner::autoswitch::Started, String> {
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

    fn park(&self, seat: &str, until: f64, why: &str) -> Result<String, String> {
        self.seats.rest_until(seat, until, why, AUTOSWITCH_BY, epoch_now()).map(|phrase| format!("rested ({phrase})"))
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
        // The CLI exits zero on policy holds too; only transport acceptance acknowledges a page.
        match push(body, "storm", "autoswitch", title).1 {
            PhoneOutcome::Sent => Ok("paged".into()),
            PhoneOutcome::Held => Err("held by the phone policy".into()),
            PhoneOutcome::NotSent => Err("duty 14 did not acknowledge phone delivery".into()),
        }
    }

    fn unrest(&self, seat: &str, why: &str) -> Result<String, String> {
        match self.seats.rest_end(seat, AUTOSWITCH_BY, "derived", Some(why), epoch_now())? {
            Some(_) => Ok("its rest ended".into()),
            None => Ok("no rest stood".into()),
        }
    }

    fn lift(&self, seat: &str, episode: &str, why: &str) -> Result<String, String> {
        self.seats.wall_lift(seat, episode, why)
    }

    fn pane(&self, seat: &str) -> Result<Option<fleetd_planner::autoswitch::DialogPane>, String> {
        let sight = self.seats.pane_sight(seat, self.seats.pane_tail_lines())?;
        Ok(sight.map(|s| fleetd_planner::autoswitch::DialogPane {
            screen: s.screen,
            binding: s.binding.map(|b| fleetd_planner::autoswitch::DialogBinding { pane: b.pane, generation: b.generation, session: b.session }),
        }))
    }

    /// ONE Enter through duty 2's fenced write ([`fleetd_seats::SeatsDuty::type_if`]), claimed once per conversation
    /// generation and limit refusal ([`dialog_attempt`]).
    fn enter(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, refusal: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &dialog_attempt(refusal), fleetd_seats::duty::FenceWrite::Enter, self.seats.pane_tail_lines(), expect))
    }

    /// ONE resume line through the same fence, into a composer the host's conditional send proves empty.
    fn type_line(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, refusal: &str, line: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &dialog_attempt(refusal), fleetd_seats::duty::FenceWrite::Line(line), self.seats.pane_tail_lines(), expect))
    }

    /// One key of the account question's answer through the same fence (`FenceWrite::Answer`), claimed once per step and
    /// conversation generation ([`ACCOUNT_ATTEMPT`]). `autoswitch.account_copy_auto_send` decides whether one is ever asked.
    fn account_key(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, key: fleetd_planner::autoswitch::DialogKey, step: &str, expect: &dyn Fn(&str) -> bool) -> Result<fleetd_planner::autoswitch::DialogSent, String> {
        use fleetd_planner::autoswitch::DialogKey;
        use fleetd_seats::duty::{AnswerKey, FenceWrite};
        let key = match key { DialogKey::Up => AnswerKey::Up, DialogKey::Down => AnswerKey::Down, DialogKey::Enter => AnswerKey::Enter };
        dialog_sent(self.seats.type_if(seat, &fence_binding(binding), &format!("{ACCOUNT_ATTEMPT}/{step}"), FenceWrite::Answer(key), self.seats.pane_tail_lines(), expect))
    }

    /// The copied session's `/rename`, through duty 2's fence ([`fleetd_seats::SeatsDuty::rename_session`]).
    fn rename(&self, seat: &str, binding: &fleetd_planner::autoswitch::DialogBinding, expect: &dyn Fn(&str) -> bool) -> Result<Option<fleetd_planner::autoswitch::DialogSent>, String> {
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
        fleetd_actuators::notify_cli::owner_push(&self.global, body, title, "decision", "decision-cards", Some(card_id))
    }
}

pub fn duties_at(global: &Path, state_root: &Path, chat_dir: &Path) -> Result<Vec<Arc<dyn Duty>>, String> {
    duties_at_home(global, state_root, chat_dir, None)
}

fn resolve_duty(global: &Path, state_root: &Path, estate_home: Option<&Path>) -> Result<fleetd_store::ResolveDuty, String> {
    let duty = fleetd_store::ResolveDuty::new(global).with_operator_bindings(state_root)?;
    let Some(home) = estate_home else {
        return Ok(duty);
    };
    let (registry_path, authored_path) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let registry = fleetd_store::registry_read::Registry::new(&registry_path, &authored_path)?;
    let scope = identity_scope(state_root)?;
    duty.with_estate_binding(state_root, &registry, scope, home)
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

/// `duties_at`, with duty 5's clock started held (`Bones::start_held`, under `bones.hold_runs_until_serving`) when `held`: the served front's composition (`run`), whose mounts never wait on a pass's first run and whose clock runs once the front serves (`Duty::serving`).
fn compose(global: &Path, state_root: &Path, chat_dir: &Path, held: bool, kernel: bool, estate_home: Option<&Path>) -> Result<Vec<Arc<dyn Duty>>, String> {
    compose_with_hub_and_opening(global, state_root, chat_dir, held, kernel, estate_home, None, None, None).map(|(duties, _)| duties)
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
    let bones = match (kernel, held) {
        (false, _) => fleetd_bones::Bones::compose(global),
        (true, true) => fleetd_bones::Bones::start_held(global),
        (true, false) => fleetd_bones::Bones::start(global),
    };
    let bones = Arc::new(bones.map_err(|e| format!("duty 5: {e}"))?);
    startlog::stage("duty 5 clock");
    // Duty 13's doctor reads duty 5's source census ("resident sources") and answers duty 11's `fleet store doctor` word.
    let kernel = Arc::clone(&bones);
    let pager_global = global.to_path_buf();
    let housekeeping = Arc::new(
        fleetd_housekeeping::HousekeepingDuty::new(global, state_root, chat_dir)
            .with_sources(Arc::new(move || kernel.cli(&["q".to_string(), "sources".to_string()]).lines))
            .with_owner_pager(Arc::new(move |text: &str| {
                fleetd_actuators::notify_cli::owner_push(&pager_global, text, "tmp quota", "storm", "tmp-quota", None)
            })),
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
    let seats = Arc::new(
        seats_duty(global, state_root, chat_dir)
            .with_rename_seams(seams)
            .with_lead_handoff(Arc::new(move |caps, who, args, check_target| {
                lead_handoff::seat_lead_handoff(&lead_handoff_settings, caps, who, args, check_target)
            })),
    );
    startlog::stage("duty 2 seats");
    let holder_live = Arc::clone(&seats);
    let verdict_of = Arc::clone(&seats);
    let verdict_batch = Arc::clone(&seats);
    let owner_notifier: Arc<dyn fleetd_tasks::owner::OwnerNotifier> =
        Arc::new(FrontOwnerNotifier { global: global.to_path_buf() });
    let preread_compute: Arc<fleetd_tasks::PrereadCompute> =
        Arc::new(fleetd_tasks::owner::preread::engine::compute);
    let review_seats = Arc::clone(&seats);
    let review_root = global.to_path_buf();
    let tasks = Arc::new(
        fleetd_tasks::Tasks::open_with_preread(global, Some(preread_compute))
            .with_land_bench(Arc::new(move |author, tip, held| {
                fleetd_chat::meld::review::land_bench(&fleetd_chat::settings::Settings::new(&review_root),
                    &review_seats.seat_reads()?, author, tip, held)
            }))
            .with_chat(Box::new(fleetd_chat::owner_cards::StoreChat::new(chat_dir, state_root).with_settings_root(global)))
            .with_owner_notifier(Arc::clone(&owner_notifier))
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
    if let Some(slots) = web_slots.as_ref() {
        // Best-effort lend: an already-bound slot (compose ran twice on one web-stack) leaves the
        // first fold bound and the detector quiet on the second, never a hard failure. Discarded
        // explicitly so clippy's unused_must_use does not flag the Result.
        let _ = slots.repeat_tasks.set(Arc::clone(&tasks));
    }
    seats.bind_seed_readers(seed_row_reader(chat_dir, state_root, global), seed_task_reader(Arc::downgrade(&tasks)));
    seats.bind_open_rows(seed_open_rows_reader(Arc::downgrade(&tasks)));
    startlog::stage("duty 8 tasks");
    let (fold, root, switch_root) = (Arc::clone(&tasks), global.to_path_buf(), global.to_path_buf());
    let task_rows: fleetd_seats::healthtick::RowsFn = Arc::new(move || {
        fold.task_rows(&fleetd_tasks::settings::Settings::load(&root)?)
    });
    let health = fleetd_seats::healthtick::Bindings {
        tasks: Some(Arc::clone(&task_rows)),
        dialog: Some(Arc::new(move || fleetd_planner::autoswitch::dialog_debt(&switch_root))),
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
            .spawn(move || fleetd_chat::pending::warm_owed_index(&warm_store));
    }
    bnw(&bones, &tasks, global, state_root, chat_dir, fab_home_override)?;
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
    residentpasses::mount(&bones, &pass_roots, &fleet_setting)?;
    residentpasses::mount_gc_pass(&bones, Arc::clone(&housekeeping))?;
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
    seat_bodies(&bones, &seats, &tasks, global, state_root, chat_dir)?;
    mount_custody_outbox(&bones, &tasks)?;
    mount_wall_turns(&bones, &seats, &fleet_setting, chat_dir, state_root)?;
    mount_wall_door(&bones, &seats, task_rows, global, &fleet_setting, chat_dir, state_root)?;
    fleetd_seats::wallparksrc::mount(&bones, Arc::clone(&seats)).map_err(|e| format!("duty 2 wall-park source: {e}"))?;
    startlog::stage("duty 2, 8 resident mounts (seat health, wake, bnw, resident passes, custody, walls)");
    let width = std::sync::Arc::new(
        fleetd_planner::width::Width::new(
            global,
            Some(width_rows(&tasks, global)),
            Some(bones.poster()),
            Some(landtell::bones(chat_dir, state_root)),
        )
        .with_hook_tasks(width_rows_hook(&tasks, global)),
    );
    // Duty 9's `fleet beacons` census reads duty 2's process census, register, state facts and waiter proofs.
    let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(Arc::clone(&seats), global, state_root, Path::new("/proc")));
    let retire_hk = Arc::clone(&housekeeping);
    let chat = Arc::new(
        fleetd_chat::ChatDuty::new(chat_dir, state_root)
            .with_settings_root(global)
            .with_census(Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>, Path::new("/proc"))
            .with_pane(Arc::new(residentpasses::PostPaneSeams::new(pass_roots.clone(), fleet_setting.clone())))
            .with_retire_rooms(Arc::new(move |args: &[&str]| {
                let out = retire_hk.serve_retire_rooms(args);
                fleetd_infra::duty::CliAnswer {
                    lines: if out.stdout.is_empty() { Vec::new() } else { out.stdout.lines().map(str::to_owned).collect() },
                    notes: if out.stderr.is_empty() { Vec::new() } else { out.stderr.lines().map(str::to_owned).collect() },
                    rc: out.rc,
                }
            })),
    );
    // Tasks already holds seat readers. A weak edge avoids keeping the resident alive through its own review view.
    let review_tasks = Arc::downgrade(&tasks);
    chat.bind_review_view(&seats, Arc::new(move |select| {
        review_tasks.upgrade().ok_or("the task resident is gone")?.with_review_rows(select)
    }));
    let width_half = std::sync::Arc::clone(&width);
    // The lane-end tick takes each subagent's running verdict from duty 10's ONE census, made below; bound once it is.
    let lane_running: Arc<std::sync::OnceLock<fleetd_planner::RunningReader>> = Arc::default();
    let lanefill_planner: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>> = Arc::default();
    // The lane-capacity sample's pace reads duty 10's held reading, made below (the same late binding as `lane_running`).
    let planner_cell: Arc<std::sync::OnceLock<Arc<fleetd_planner::Planner>>> = Arc::default();
    let lane_census = light_lane_census(global, Arc::clone(&seats), Arc::clone(&lane_running));
    let promise_sample = readiness::Sample::default();
    let last_rows = duty8_resident(&bones, &tasks, promise_sample.clone(), Arc::clone(&owner_notifier), &seats, global, state_root, &chat, &fleet_setting, Arc::clone(&lane_census), Arc::clone(&lane_running), Arc::clone(&lanefill_planner), Arc::clone(&planner_cell), Some(std::sync::Arc::new(move |ctx| {
        fleetd_planner::width::produce(&width_half, ctx)
    })))?;
    resident(&bones, global, state_root, chat_dir, &fleet_setting)?;
    frictionpass::mount(&bones, global, state_root, chat_dir, Arc::clone(&tasks), fleet_setting.clone())?;
    let recovery_bones = Arc::clone(&bones);
    let recovery_reader: fleetd_actuators::obligation_digest::RecoveryReader = Arc::new(move || {
        Ok(fleetd_actuators::obligation_digest::obligation_rows(&recovery_bones.held_obligations()))
    });
    let recovery_settings = fleet_setting.clone();
    let recovery_setting: fleetd_actuators::resident::Setting = Arc::new(move |key: &str| recovery_settings.value(key));
    let recovery_skip = recovery_skip(chat.store().clone(), Some(Arc::clone(&width)));
    fleetd_actuators::obligation_digest::mount_with_filter(
        &bones,
        Arc::clone(&recovery_reader),
        landtell::bones(chat_dir, state_root),
        recovery_setting,
        Some(recovery_skip),
    )?;
    pushes(&bones, global)?;
    outbound(&bones, global, chat_dir, state_root, Some(last_rows))?;
    mount_duty11_bodies(&bones, global, state_root)?;
    startlog::stage("duty 8, 10 resident (width, idle seat, pushes, outbound)");
    // Duty 10's plan-pace family census asks duty 2's process census which memo-less seats are gone; its free-slots memo
    // writer adopts seats from that census, reads a seat's project from the chat roster, and files each harness's session
    // where duty 2's census reads it.
    let (fold, verdicts, programs, census) = (Arc::clone(&tasks), Arc::clone(&seats), Arc::clone(&seats), Arc::clone(&seats));
    let (pull_fold, digest_fold) = (Arc::clone(&tasks), Arc::clone(&tasks));
    let owner_push = notify_push(global, state_root);
    let owed_chat = Arc::clone(&chat);
    let beacons_reader = chat.beacon_reader(Arc::clone(&census_reads));
    let dispatch_tasks = Arc::clone(&tasks);
    let planner = Arc::new(fleetd_planner::Planner::with(global, fleetd_planner::board::Sources {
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
        rows: Some(Arc::new(move || census.live_rows())),
        chat_dir: Some(chat_dir.to_path_buf()),
        sessions_dir: Some(state_root.to_path_buf()),
        custody: Some(state_root.join(fleetd_planner::overrides::RECORD)),
        autoswitch: Some(Arc::new(AutoswitchSeams::new(Arc::clone(&seats))
            .with_chat(chat_dir, state_root, fleet_setting.clone())
            .with_owner_push(Arc::clone(&owner_push))
            .with_orca_agy())),
        pull: Some(Arc::new(move |n: usize| pull_fold.pull(n))),
        digest: Some(Arc::new(move || digest_fold.custody_digest(30))),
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
    // `fleet q code-mode` (duty 10's projection on duty 5's clock) reads each seat's sessions and config home from duty 2.
    let seat_sessions = Arc::clone(&seats);
    bones
        .project("code-mode", 10, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: fleetd_planner::codemode::DOC.to_owned(),
            body: Box::new(fleetd_planner::codemode::CodeMode::new(global, Arc::new(move || seat_sessions.claude_sessions()))),
        })
        .map_err(|e| format!("duty 10 code-mode: {e}"))?;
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
    // Duty 10's proxy-dead wall pass on duty 5's clock: the seat-health api fold over proxy-usage.jsonl, the per-seat
    // wall judgment, and the stated-ledger write or lift, when the ledger gains bytes and once at mount.
    bones
        .mount("timer:pass:proxy-dead-wall", fleetd_bones::clock::Mount {
            inputs: vec![
                fleetd_bones::clock::Input::File(fleetd_planner::proxywall::ledger_path(global)),
                fleetd_bones::clock::Input::File(fleetd_planner::proxywall::stamp_path(global)),
            ],
            due_in: None,
            at_start: true,
            doc: fleetd_planner::proxywall::PASS_DOC.to_owned(),
            body: Box::new(fleetd_planner::proxywall::WallPass::new(global).with_page(wall_page(&fleet_setting, &seats, chat_dir, state_root))),
        })
        .map_err(|e| format!("duty 10 proxy-dead wall: {e}"))?;
    usage_passes(&bones, global, &seats, landtell::bones(chat_dir, state_root), Arc::clone(&owner_push))?;
    let agy_first = fleetd_planner::settings::Settings::load(global).ok().and_then(|s| s.number("autoswitch.agy_usage_first_s")).unwrap_or(60.0);
    let agy_seats = Arc::clone(&seats);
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
                .with_orca(agy_orca)),
        })
        .map_err(|e| format!("duty 10 agy-usage: {e}"))?;
    let money_first = fleetd_planner::settings::Settings::load(global)
        .ok()
        .and_then(|s| s.number("moneyread.first_s"))
        .unwrap_or(45.0);
    bones
        .mount(fleetd_planner::moneyread::PASS_ID, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(money_first.max(1.0))),
            at_start: false,
            doc: fleetd_planner::moneyread::PASS_DOC.to_owned(),
            body: Box::new(fleetd_planner::moneyread::Pass::new(global, Arc::new(fleetd_planner::moneyread::curl_send))),
        })
        .map_err(|e| format!("duty 10 moneyread: {e}"))?;
    startlog::stage("duty 10 planner and its passes (code-mode, vendor-usage, proxy-dead wall, usage, agy-usage, moneyread)");
    let cost_sessions = Arc::clone(&seats);
    // Agent-cost keeps its existing handled-or-held success semantics.
    let push: fleetd_planner::Push = Arc::new(move |body, kind, source, title| owner_push(body, kind, source, title).0.rc == 0);
    let top_fold = Arc::clone(&tasks);
    let lead_fold = Arc::clone(&tasks);
    let (fleet_home, default_fab_home) = fleetd_gates::land::duty::homes(global);
    let fab_home = fab_home_override.map(Path::to_path_buf).unwrap_or(default_fab_home);
    let proj_bones = Arc::clone(&bones);
    let proj_fab_global = fab_home.join("_global");
    tasks.with_projections_reader(Arc::new(move || Ok(proj_bones.projections_inventory(&proj_fab_global))));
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
        // The family-lanes derivation records the split seat holding the top open row of duty 8's task fold.
        top: Some(Arc::new(move |seats: &[String]| match top_fold.open_rows() {
            Err(why) => serde_json::json!({"seat": null, "why": format!("the work-graph rank did not read ({why})")}),
            Ok(rows) => {
                let records = rows.into_iter().filter_map(|r| Some((r.get("id")?.as_str()?.to_owned(), r))).collect();
                let t = fleetd_bones::lane_passes::top_holder(&records, seats);
                serde_json::json!({"seat": t.seat, "row": t.row, "title": t.title, "priority": t.priority, "why": t.why})
            }
        })),
        rest: Some(Arc::new(FamilyRestDoor { seats: Arc::clone(&seats) })),
        // The lead's hourly row reads the plan project's authored lead (its queued rows and custody receipts are the
        // board sources' `pull` and `digest`, bound above).
        lead_of: Some(Arc::new(move |project: &str| lead_fold.project_lead(project))),
        notice_post: Some(landtell::proxywatch_post(chat_dir, state_root)),
        trunk: Some(planlead_trunk(global)),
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
            payload: o.payload,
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
    // Duty 4's land service with every door the front binds: its conflict refusals told through duty 9, its lane
    // receipts and gate CPU read from duty 3's job records, its meter's band rows filed through duty 8, and the red
    // cap's cure claims read from the custody ledger `fab work claim` writes.
    let land_registry = Arc::clone(&store);
    let land = Arc::new(
        fleetd_gates::land::LandDuty::new(global)
            .with_repo_binding(move |project, repo| land_registry.bound_land_root(project, repo))
            .with_release_tree(phase::own_release_root())
            .with_tell(landtell::tell(chat_dir, state_root))
            .with_room_post(landtell::room_post(chat_dir, state_root))
            .with_claims_root(global)
            .with_receipts(landfab::receipts(&fab_home))
            .with_tasks(landtasks::tasks(global, state_root, Arc::clone(&tasks))),
    );
    let eval_settings = fleet_setting.clone();
    let eval = Arc::new(fleetd_gates::evalstatus::EvalDuty::new(
        global,
        Arc::new(move |key: &str| eval_settings.found(key)),
    )?);
    startlog::stage("duty 9 chat and beacons, duty 4 land and conflict");
    let keeper = keeper_watch(&bones, global, chat_dir, state_root, &land)?;
    conflict(&bones, global, &keeper)?;
    let resume_slot: Arc<std::sync::OnceLock<fleetd_bones::flips::Resume>> = Arc::default();
    let resume_forward = {
        let slot = Arc::clone(&resume_slot);
        Arc::new(move |key: &str| match slot.get() {
            Some(f) => f(key),
            None => format!("{key}: incident watch not bound yet"),
        }) as fleetd_bones::flips::Resume
    };
    let flips_handle = flips(&bones, global, &keeper, Some(resume_forward))?;
    rollout(&bones, &keeper)?;
    bones
        .mount(sharedff::PASS, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: Some(sharedff::first(global)),
            at_start: false,
            doc: sharedff::PASS_DOC.to_owned(),
            body: Box::new(sharedff::Tick::new(global, phase::own_release_root())),
        })
        .map_err(|e| format!("duty 1 shared-ff: {e}"))?;
    let waits_setting = fleet_setting.clone();
    let waits_keeper = Arc::clone(&keeper);
    fleetd_bones::waits::mount(
        &bones, global, &fab_home.join("_global"),
        Box::new(move |key| waits_setting.value(key)),
        Box::new(move |now| fleetd_gates::watch::lands::wait_markers(&waits_keeper, now)),
        lane_census,
    ).map_err(|e| format!("duty 5 waits: {e}"))?;
    let (session_start, signed_chat) = sessionseam::seam(global.to_path_buf(), state_root.to_path_buf(), Arc::clone(&chat));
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
    let writer = phase::is_live_resident().then(look::systemctl);
    let tail_hooks = Arc::clone(&hooks);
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
        let installed_dir = skills_setting.text("culture.installed_dir");
        let hub_res = fleetd_housekeeping::doctor::read_skills_hub(Some(&skills_fab_global));
        fleetd_bones::stack_pass::hub::sample_skills_health(
            &culture,
            &skills_global,
            installed_dir.as_deref(),
            skills_release.as_deref(),
            hub_res,
        )
    });
    let discard_probe: Option<fleetd_bones::stack_pass::hub::DiscardProbe> = phase::is_live_resident()
        .then(|| Arc::new(fleetd_bones::stack_pass::hub::fstrim_status) as fleetd_bones::stack_pass::hub::DiscardProbe);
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
        dead_triggers: phase::is_live_resident().then(look::live_dead_triggers),
    });
    let seat_of = seat_births_resolver(Arc::clone(&seats), global, state_root, chat_dir);
    let hub = look::mount_seat(
        &bones,
        look::Roots::live(),
        writer.clone(),
        Some(hook),
        Some(fleetd_bones::stack_pass::hub::clock_cost(bones.job_costs())),
        Some(seat_of),
        None,
        front,
    )
    .map_err(|e| format!("duty 5 stack look: {e}"))?;
    // Duty 13's resident incident watch mounted after `hub` so it binds live `stack_pass` vitals,
    // trunk keeper state, planner quota headroom, hook homes, seat leads, handover state, and repairs.
    let incidents_resume = residentpasses::mount_incidents_pass(
        &bones,
        &pass_roots,
        Arc::clone(&housekeeping),
        fleet_setting.clone(),
        flips_handle,
        web_slots.clone(),
        Some(Arc::clone(&keeper)),
        Some(Arc::clone(&hub)),
        fab_home.clone(),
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
                &keeper,
                &fab_home,
                &seats,
                &planner,
                &tasks,
                &chat,
                &census_reads,
                promise_sample,
            ),
        )
        .map_err(|e| format!("duty 5 stack layers: {e}"))?;
    } else {
        bones.note_test_front_gated(&[fleetd_bones::stack_pass::layers::LOOK, fleetd_bones::stack_pass::layers::readiness::SUB]);
    }
    if phase::own_release_root().is_some() {
        let kill = Some(fleetd_bones::stack_pass::births::live_kill());
        let mains_seats = Arc::clone(&seats);
        let mains: fleetd_bones::stack_pass::births::Mains = Arc::new(move |seat: &str| {
            let census = mains_seats.walk_census();
            let mine = census.by_seat.get(seat).cloned().unwrap_or_default();
            census
                .rows
                .iter()
                .filter(|r| !r.child && mine.contains(&r.pid))
                .filter_map(|r| u64::try_from(r.pid).ok())
                .collect()
        });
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
        let incidents = bones.settings().text("incidents.lead_seat");
        let keeper = escalation(global);
        let lead: fleetd_bones::sensors::Lead = Arc::new(move || Some(incidents.clone()).filter(|s| !s.is_empty()).or_else(|| keeper()));
        let (rows, checks) = fleetd_bones::sensors::from_stack(&hub, bones.settings(), global);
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
        fleetd_actuators::Score::new(global, state_root)
            .with_tasks(Arc::new(move || {
                let st = fleetd_tasks::settings::Settings::load(&score_tasks_global)
                    .map_err(|e| format!("the task settings did not read: {e}"))?;
                let rows = score_tasks
                    .union_rows(&st)
                    .map_err(|e| format!("the task fold did not read: {e}"))?;
                Ok(rows.rows.iter().map(|(id, row)| (id.clone(), (**row).clone())).collect())
            }))
            .with_verdicts(Arc::new(move || tick::read_land_meter_verdicts(&score_meter_global)))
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
    let release = Arc::new(fleetd_release::ReleaseDuty::new(global).with_export_check(tick::export_check));
    let modules_tools = Arc::new(modules_tools::ModulesToolsDuty::new(
        Arc::clone(&release),
        phase::own_release_root(),
    ));
    // The release print (fleetd-actuators resident.rs `report_unmounted`): a job whose setting says run and whose
    // body is not mounted says so in the start log, instead of staying dark. It reads only, so a held front hears it. Last
    // in the composition: read before the later duties mounted, it named their jobs unmounted at every start.
    fleetd_actuators::resident::report_unmounted(&bones, install_kind(global));
    Ok((vec![
        precompute,
        modules_tools,
        bones,
        hooks,
        release,
        planner,
        tasks,
        signed_chat,
        store,
        Arc::new(fleetd_store::EventsDuty::new(state_root).with_settings_root(global)),
        Arc::new(fleetd_store::ReplicaDuty::new(global)),
        Arc::new(togglecli::Switches(Arc::clone(&settings_duty))),
        settings_duty,
        Arc::new(map),
        housekeeping,
        seats,
        Arc::new(fleetd_console::ConsoleDuty::new(global, state_root, chat_dir)),
        Arc::new(fleetd_actuators::FireList::new(global)),
        Arc::new(fleetd_actuators::Clarity::new(global)),
        reflex,
        Arc::new(fleetd_actuators::SecretsNotify::new(global, state_root)),
        Arc::new(fleetd_actuators::Elder::new(global)),
        Arc::new(fleetd_actuators::Superfan::new(global, state_root).with_land_watch(phase::own_land_watch()).with_poster(Arc::new(|global: &Path, room: &str, text: &str| {
            tick::post_machine_row(global, room, fleetd_actuators::superfan::SENDER, text, None).map(drop)
        }))),
        score,
        digest,
        Arc::new(fleetd_actuators::Interview::new(global)),
        land,
        eval,
        Arc::new(notary::NotaryDuty::new(global, state_root)),
    ], hub))
}

fn seed_task_text(row: &serde_json::Value) -> String {
    let row = row.as_object();
    let field = |key: &str, default: &str| {
        row.and_then(|r| r.get(key)).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).unwrap_or(default).to_owned()
    };
    let mut parts = vec![
        format!("Title: {}", field("title", "(untitled)")),
        format!(
            "Status: {} | Priority: {} | Owner: {} | Project: {}",
            field("status", "unknown"),
            field("priority", "-"),
            field("owner", "-"),
            field("project", "-"),
        ),
    ];
    for (key, label) in [("note", "Note"), ("closed_reason", "Closed reason")] {
        if let Some(text) = row.and_then(|r| r.get(key)).and_then(serde_json::Value::as_str).filter(|s| !s.trim().is_empty()) {
            parts.push(format!("{label}: {}", text.trim()));
        }
    }
    let comments: Vec<String> = row.and_then(|r| r.get("comments")).and_then(serde_json::Value::as_array).into_iter().flatten().filter_map(|c| {
        let c = c.as_object()?;
        let text = c.get("text").or_else(|| c.get("body")).and_then(serde_json::Value::as_str)?.trim().to_owned();
        if text.is_empty() { return None; }
        let who = c.get("from").or_else(|| c.get("by")).or_else(|| c.get("author")).and_then(serde_json::Value::as_str).unwrap_or("unknown");
        let ts = c.get("ts").and_then(serde_json::Value::as_str).unwrap_or("");
        Some(format!("  - [{who} @ {ts}] {text}"))
    }).collect();
    if !comments.is_empty() {
        parts.push("Comments:".to_owned());
        parts.extend(comments);
    }
    parts.join("\n")
}

/// The seat's open task-fold rows: every open row owned by `seat`, as task-fold records.
fn seed_open_rows_reader(tasks: std::sync::Weak<fleetd_tasks::Tasks>) -> fleetd_seats::duty::OpenRowsFn {
    Arc::new(move |seat: &str| {
        let Some(tasks) = tasks.upgrade() else { return Vec::new() };
        let Ok(rows) = tasks.open_rows() else { return Vec::new() };
        rows.into_iter()
            .filter(|row| {
                row.get("owner").and_then(serde_json::Value::as_str).map(str::trim).is_some_and(|o| o.eq_ignore_ascii_case(seat.trim()))
            })
            .collect()
    })
}

fn seed_task_reader(tasks: std::sync::Weak<fleetd_tasks::Tasks>) -> fleetd_seats::experts::SeedTaskReader {
    Arc::new(move |ids: &[String]| {
        let Some(tasks) = tasks.upgrade() else {
            return ids.iter().map(|id| Err(format!("task {id}: the task fold is not composed yet, so nothing was read"))).collect();
        };
        let rows = match tasks.rows() {
            Ok(rows) => rows,
            Err(why) => return ids.iter().map(|id| Err(format!("task {id}: {why}"))).collect(),
        };
        ids.iter().map(|token| {
            let Some(norm) = fleetd_tasks::record::normalize_id(token.trim()) else {
                return Err(format!("task {token}: not a task id fleet can name (want task/<id>, #<id>, or <id>)"));
            };
            let bare = norm.strip_prefix("task/").unwrap_or(&norm);
            let row = rows.iter().find(|row| {
                row.get("id").and_then(serde_json::Value::as_str).is_some_and(|id| id == norm || id == bare)
            });
            match row {
                Some(row) => Ok(fleetd_seats::experts::SeedTask {
                    value: serde_json::json!({"id": row.get("id"), "title": row.get("title")}),
                    text: seed_task_text(row),
                }),
                None => Err(format!("task {token}: task not found")),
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
    let proxy_global = global.to_path_buf();
    let scope_admin = state_root.join(keys::ADMIN_KEY_FILE);
    fleetd_seats::SeatsDuty::new(global, state_root, Some(chat_dir.to_path_buf()))
        .with_scope_admin(Arc::new(move || keys::public_key(&scope_admin)))
        .with_proxy_ensure(Arc::new(move |record| fleetd_store::proxyconfig::ensure(record, &proxy_global)))
        .with_grants_card(Arc::new(|global: &Path, settings: &std::collections::BTreeMap<String, serde_json::Value>, seat: &str| fleetd_store::grants::card(global, settings, Some(seat))))
        // The wall door's own page door: ending its rest early takes its notice back from the seat that read it.
        .with_seat_tell(landtell::bones(chat_dir, state_root))
        .with_room_post(landtell::bones_room(chat_dir, state_root))
        .with_learn({
            let global = global.to_path_buf();
            Arc::new(move |caps, args| fleetd_actuators::slice::seat_learn(&global, caps, args))
        })
        .with_helper_ack({
            let (global, state_root, chat_dir) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
            Arc::new(move |row: &str, seat: &str, session: Option<&str>, note: Option<&str>, evidence: &[(String, String)]| {
                let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
                let settings = fleetd_chat::settings::Settings::new(state_root.as_path());
                let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
                let mut args: Vec<String> = vec![row.to_owned(), "done".to_owned()];
                for (k, v) in evidence { args.push(format!("--{k}")); args.push(v.clone()); }
                let (lines, notes, rc) = acker.render_with(&args, seat, note, session, None, None);
                if rc == 0 { Ok(()) } else { Err(notes.into_iter().chain(lines).collect::<Vec<_>>().join(" ")) }
            })
        })
        .with_toggle({
            let global = global.to_path_buf();
            Arc::new(move |caps, who, args| crate::togglecli::seat_toggle(&global, caps, who, args))
        })
        .with_default_grants(default_grants(global))
        // The seat facts (turn, answered, line) read duty 11's settings fold by key, as the console's seat walk does:
        // unbound, every key the host override does not carry read unread and the line stayed Unknown.
        .with_fact_settings(Arc::new(server::FleetSettings::new(global, state_root)))
        // Every fold runs in `fleetd fold-child` under compaction.fold_child_memory_bytes, never in this process.
        .with_fold_runner(fleetd_seats::foldjob::child_runner(None))
        .with_capacity_fold(capacity_fold(global))
        .with_proxy_units(Arc::new(fleetd_seats::proxy::SystemUnits::default()))
        .with_program_path(std::env::var_os("PATH"))
        .with_panequota_run(Arc::new(fleetd_seats::panequota::systemctl))
        .with_background_census(fleetd_planner::census::background_censuses(global))
        .with_live_subagents(fleetd_planner::census::rest_reader(global))
        .with_drop_poster({
            let (global, state_root, chat_dir) = (global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
            Arc::new(move |row: &serde_json::Map<String, serde_json::Value>| {
                let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
                let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
                let product = fleetd_store::settings::products::Product::fleet(&global, None, fleetd_store::settings::catalog::Catalog::shipped_fleet_arc());
                let setting = |key: &str| product.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
                let room = setting("chat.alerts_room").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "alerts".to_owned());
                let lead = setting("seats.integrator_seat").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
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

fn seed_row_reader(chat_dir: &std::path::Path, state_root: &std::path::Path, global: &std::path::Path) -> fleetd_seats::experts::SeedRowReader {
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    Arc::new(move |ids: &[String]| {
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        fleetd_chat::locate::locate_rows(&store, ids, "expert build --rows")
            .into_iter()
            .map(|found| {
                let (id, room) = found?;
                let checked = fleetd_chat::rows::read_checked(&store, &room);
                let Some(index) = checked.matching(&id).first().copied() else {
                    return Err(format!("no message matches id {id} in room {room}"));
                };
                let row = &checked.rows[index];
                Ok(fleetd_seats::experts::SeedRow {
                    value: serde_json::json!({"id": id, "room": room, "from": fleetd_chat::render::field(row, "from", "unknown"),
                        "ts": fleetd_chat::render::field(row, "ts", ""), "text": fleetd_chat::render::field(row, "text", "")}),
                    text: fleetd_chat::render::field(row, "text", ""),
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
        let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None);
        assert_eq!(got, Ok(()), "a dead copied agent and a clean census of the fold's harness relaunch");

        fold(&launch);
        agent("tool_use");
        let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None);
        assert!(got.as_ref().is_err_and(|e| e.contains("live background work") && e.contains("copied lane")), "{got:?}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod family_rest_door {
    use fleetd_planner::familylanes::{self, Fam, Step};
    use fleetd_seats::census::{Census, Kind, Row};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn the_family_rest_rests_an_idle_seat_whose_session_has_a_subagents_folder() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("current-family-rest-door-{pid}"));
        let _ = fs::remove_dir_all(&root);
        let (global, home) = (root.join("_global"), root.join("home"));
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(state_root.join("seats")).unwrap();
        let session = format!("11111111-2222-4333-8444-{pid:012x}");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // Its turn ended ten seconds ago (the hooks' counters), and its one subagent ended its own turn.
        let counters = fleetd_seats::gather::counters_path(&global, &session);
        fs::create_dir_all(counters.parent().unwrap()).unwrap();
        fs::write(&counters, json!({"turn-opened-at": now - 60.0, "call-at": now - 30.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
        let folder = home.join("projects/-w-p");
        let subs = folder.join(&session).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let ended = json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}});
        let line = serde_json::to_string(&ended).unwrap() + "\n";
        fs::write(folder.join(format!("{session}.jsonl")), &line).unwrap();
        fs::write(subs.join("agent-a1.jsonl"), &line).unwrap();
        // Both transcripts were last written before the turn ended (a later write reads as work in flight, crate::working).
        let before_end = std::time::SystemTime::now() - std::time::Duration::from_secs(20);
        for path in [folder.join(format!("{session}.jsonl")), subs.join("agent-a1.jsonl")] {
            fs::File::options().write(true).open(path).unwrap().set_modified(before_end).unwrap();
        }
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut record = json!({"v": 2, "seat": "s1", "harness": "claude-native", "session": session,
                                "config_home": home.display().to_string()}).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "s1", &mut record).unwrap();
        // Its one live harness, as the process census reads it (no process is signalled: an idle seat is never frozen).
        let mut census = Census::default();
        census.rows.push(Row {
            pid: 4242, ppid: 1, starttime: 100, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("s1".into()), home: None, session: Some(session.clone()), session_via: Some("harness"), attribution: "env",
            family_env: None, session_shared: false, harness_pid: Some(4242), cwd: None, pane: None, leader: Some(4242),
            parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert("s1".into(), vec![4242]);
        let duty = super::seats_duty(&global, &state_root, &state_root.join("chat"))
            .with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(Vec::new())));
        let door = super::FamilyRestDoor { seats: Arc::new(duty) };

        // The flash family is tight and its priority rests s1 (a measured, fresh, paced plan).
        let budget = fleetd_planner::words::budget("flash=2:split=s1/1+b/1", &fleetd_planner::clock::Clock::utc(now));
        let mut fam = Fam::new(&budget, budget.weights.clone());
        fam.priority.mode = "priority";
        fam.priority.why = "tight: 1 derived < 2 split lanes".into();
        fam.priority.rest = vec!["s1".into()];
        (fam.priority.fresh, fam.priority.paced) = (true, true);
        let fams = BTreeMap::from([("flash".to_owned(), fam)]);
        let busy = |seat: &str| fleetd_planner::familylanes::RestDoor::busy(&door, seat);
        let steps = familylanes::rest_plan(&fams, &BTreeMap::new(), &|_| Ok(None), &busy);
        assert!(matches!(steps.as_slice(), [(Step::Rest, seat, _, _)] if seat == "s1"),
                "an idle seat with a subagents folder is rested, not deferred: {steps:?}");
        let because = &steps[0].3;
        fleetd_planner::familylanes::RestDoor::rest(&door, "s1", because).unwrap();
        let rested = fleetd_seats::lifecycle::read_rest(&global, "s1");
        let _ = fs::remove_dir_all(&root);
        match rested {
            fleetd_seats::lifecycle::RestReading::Read(Some(rec)) => assert_eq!(rec.by, familylanes::REST_BY, "{rec:?}"),
            other => panic!("s1's family rest is recorded through duty 2's door: {other:?}"),
        }
    }

    #[test]
    fn the_family_rest_marks_a_seat_whose_custody_fence_another_hand_holds() {
        let root = std::env::temp_dir().join(format!("current-family-rest-fence-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        fs::create_dir_all(state_root.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        let duty = super::seats_duty(&global, &state_root, &chat)
            .with_runtime(root.join("proc"), Arc::new(|_| Census::default()), Arc::new(|| Ok(Vec::new())));
        let door = super::FamilyRestDoor { seats: Arc::new(duty) };
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let fence_chat = chat.clone();
        let holder = std::thread::spawn(move || {
            let _fence = fleetd_seats::record::enter_custody(&fence_chat, "x").unwrap();
            held_tx.send(()).unwrap();
            let _ = done_rx.recv();
        });
        held_rx.recv().unwrap();
        assert!(fleetd_seats::record::enter_custody(&chat, "x").is_err(), "another hand holds x's custody fence");
        let because = "family lanes flash: pace 2.00%/h over 1.00%/h sustainable leaves 1 of 2 split lanes";
        let got = fleetd_planner::familylanes::RestDoor::rest(&door, "x", because);
        done_tx.send(()).unwrap();
        holder.join().unwrap();
        let rested = fleetd_seats::lifecycle::read_rest(&global, "x");
        let _ = fs::remove_dir_all(&root);
        assert_eq!(got, Ok(()));
        assert!(matches!(rested, fleetd_seats::lifecycle::RestReading::Read(Some(ref rec)) if rec.by == familylanes::REST_BY), "{rested:?}");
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
}

/// Read each live non-retired/non-archived seat's effective release against `live_release` for `fleet q stack` Layer 4
/// (`seats not on the live release`), from the surfaces it runs fleet code through now (SeatsDuty::seat_release_surfaces):
/// a seat whose surfaces all resolve through the estate's live link is current whatever its launch record names; a
/// surface naming another release outright puts it off; a seat nothing reads for is `unknown` with why. Counts go by
/// harness family (the record's `harness`, a vendor CLI's own `cli` beside it). Fails closed (`Err`) when
/// `live_release` is unset/invalid or the proc census did not read complete.
fn read_seat_releases(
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
    let (live_rows, records) = seats
        .live_seat_pids_and_shared_records()?
        .ok_or_else(|| "the process census did not read complete, so live seat releases are unread".to_owned())?;
    let mut checked = 0u64;
    let mut off_release = Vec::new();
    let mut unknown = Vec::new();
    let mut families: std::collections::BTreeMap<String, fleetd_bones::stack_pass::layers::FamilyReleases> = Default::default();
    for (seat, rows) in live_rows {
        if rows.is_empty() {
            continue;
        }
        let rec = records.get(&seat).map(Arc::as_ref);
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
        let first_cli = rows.first().and_then(|(_, _, cli)| cli.as_deref()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let family = match text(rec.and_then(|r| r.get("cli"))).or(first_cli) {
            Some(cli) if harness == "vendor-cli" => format!("{harness}/{cli}"),
            _ => harness,
        };
        let count = families.entry(family).or_default();
        let pid_starts: Vec<(i64, Option<u64>)> = rows.iter().map(|&(pid, st, _)| (pid, st)).collect();
        match seats.seat_release_surfaces(&seat, rec, &pid_starts) {
            Err(why) => {
                count.unread += 1;
                unknown.push((seat, why));
            }
            Ok(surfaces) => match surfaces.iter().find(|s| !s.follows_live && s.sha != live_release) {
                Some(s) => {
                    count.off += 1;
                    off_release.push((seat, s.sha.clone(), s.surface.clone()));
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

/// Live non-retired registered seat names from duty 2's census and register (skips per-row provider attribution).
fn live_seat_names(seats: &fleetd_seats::SeatsDuty) -> Result<Vec<String>, String> {
    let (live_rows, records) = seats
        .live_seat_pids_and_shared_records()?
        .ok_or_else(|| "the process census did not read complete".to_owned())?;
    // `records` drops a registered seat whose record does not read; that seat is still live and still judged, so only a
    // process the register never named (a stray) is skipped here, never a seat whose record went unreadable.
    let registered = seats.registered_names()?;
    let mut out = Vec::new();
    for (seat, rows) in live_rows {
        if rows.is_empty() {
            continue;
        }
        let Some(rec) = records.get(&seat) else {
            if registered.contains(&seat) {
                out.push(seat);
            }
            continue;
        };
        if ["retired", "archived"]
            .iter()
            .any(|k| rec.get(*k).is_some_and(|v| !v.is_null() && v != &serde_json::Value::Bool(false)))
        {
            continue;
        }
        out.push(seat);
    }
    Ok(out)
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
fn token_binding(
    rows: &[serde_json::Value],
    config_home: Option<&str>,
    family: Option<&str>,
    settings: &fleetd_planner::settings::Settings,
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
                match fleetd_seats::who::account_of(fleetd_planner::usageread::NATIVE, home) {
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

fn wall_park_state(
    park: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<fleetd_bones::stack_pass::PoolState> {
    use fleetd_bones::stack_pass::PoolState;
    use serde_json::Value;
    let w = park.filter(|w| matches!(w.get("phase").and_then(Value::as_str), Some("parking" | "parked" | "wake_due")))?;
    let since = w.get("parked_at").and_then(Value::as_f64).or_else(|| w.get("observed_at").and_then(Value::as_f64));
    let reset_stated = w.get("reset_at").and_then(Value::as_f64).is_some();
    Some(PoolState::Walled { since, reset_stated })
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
        let reset_stated = p.reset_h.is_some()
            || p.pace_reset_h.is_some()
            || p.room
                .get("walled_until")
                .and_then(Value::as_f64)
                .is_some_and(|until| until.is_finite() && until > now);
        return Read::Known(PoolState::Walled { since: None, reset_stated });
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
) -> fleetd_bones::stack_pass::Read<fleetd_bones::stack_pass::PoolState> {
    use fleetd_bones::stack_pass::Read;
    if let Some(parked) = wall_park_state(park) {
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

/// Classify a live seat's open owned task rows into `(has_work, rerouted)` for Layer 6 (`tokens`).
/// Uses `fleetd_tasks::places::row_placement` (`door_claim` + `!lapsed` at `now`) as the single source
/// of truth:
/// - deliberately held rows (`RowPlacement::Held`) are excluded from runnable work;
/// - any live `placed`/`picked` door claim on `seat` itself is positive non-transfer evidence (`Known(false)`);
/// - every runnable row carrying a live door claim on a different seat proves transfer (`Known(true)`);
/// - otherwise (`RowPlacement::None`: unplaced, released, lapsed, absent/mismatched `claimed:` ref, or
///   missing/blank seat) custody is unknown (`Unread`).
fn token_work_and_reroute(
    rows: &[serde_json::Value],
    seat: &str,
    now: f64,
) -> (fleetd_bones::stack_pass::Read<bool>, fleetd_bones::stack_pass::Read<bool>) {
    use fleetd_bones::stack_pass::Read;
    use fleetd_tasks::places::{row_placement, RowPlacement};
    use serde_json::Value;

    let mut runnable = false;
    let mut same_seat = false;
    let mut unknown = false;
    for row in rows {
        if row.get("owner").and_then(Value::as_str) != Some(seat) {
            continue;
        }
        match row_placement(row, now) {
            RowPlacement::Held => continue,
            RowPlacement::Live(dest) if dest == seat => {
                runnable = true;
                same_seat = true;
            }
            RowPlacement::Live(_) => {
                runnable = true;
            }
            RowPlacement::None => {
                runnable = true;
                unknown = true;
            }
        }
    }
    if !runnable {
        return (Read::Known(false), Read::Known(false));
    }
    if same_seat {
        return (Read::Known(true), Read::Known(false));
    }
    if unknown {
        return (Read::Known(true), Read::Unread("owned work placement custody unread".into()));
    }
    (Read::Known(true), Read::Known(true))
}

/// Read the existing token-board tier table (`<global>/token-board/tier-table.json`) once per Layer-6 read.
/// Absent or unreadable files return an empty list (fail closed: no seat is presumed tier-3).
fn load_tier_table(global: &Path) -> Vec<serde_json::Value> {
    let path = global.join("token-board").join("tier-table.json");
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else {
        return Vec::new();
    };
    let Ok(doc) = fleetd_infra::json::decode::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    doc.get("meters")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .or_else(|| doc.as_array().cloned())
        .unwrap_or_default()
}

/// Resolve a seat's declared tier word (`paced`, `scheduled`, `always-on`, ...) from `tier-table.json`.
/// Exact seat matches (`match.seat`, `match.pool = "seat <seat>"`, `match.pool = "<seat> pool"`) take
/// precedence over family/unmetered-pool matches (`match.family`, `match.pool = "<family> pool (unmetered)"`).
/// Unknown match keys never match; conflicting tiers at the same specificity fail closed (`None`).
fn seat_tier_from_table<'a>(
    table: &'a [serde_json::Value],
    seat: &str,
    families: &[&str],
) -> Option<&'a str> {
    let seat_pool_prefix = format!("seat {seat}");
    let seat_pool_suffix = format!("{seat} pool");
    let mut seat_tiers: Vec<&'a str> = Vec::new();
    let mut fam_tiers: Vec<&'a str> = Vec::new();
    for entry in table {
        let Some(tier) = entry.get("tier").and_then(serde_json::Value::as_str).map(str::trim).filter(|t| !t.is_empty()) else {
            continue;
        };
        let Some(m) = entry.get("match").and_then(serde_json::Value::as_object).filter(|o| !o.is_empty()) else {
            continue;
        };
        let mut all_ok = true;
        let mut seat_specific = false;
        for (k, v) in m {
            let Some(val) = v.as_str().map(str::trim).filter(|s| !s.is_empty() && *s != "UNKNOWN") else {
                all_ok = false;
                break;
            };
            match k.as_str() {
                "seat" => {
                    if val == seat {
                        seat_specific = true;
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                "pool" => {
                    if val == seat_pool_prefix || val == seat_pool_suffix {
                        seat_specific = true;
                    } else if !families.iter().any(|f| val == format!("{f} pool (unmetered)")) {
                        all_ok = false;
                        break;
                    }
                }
                "family" => {
                    if !families.contains(&val) {
                        all_ok = false;
                        break;
                    }
                }
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok {
            continue;
        }
        let dst = if seat_specific { &mut seat_tiers } else { &mut fam_tiers };
        if !dst.contains(&tier) {
            dst.push(tier);
        }
    }
    if !seat_tiers.is_empty() {
        return match seat_tiers.as_slice() {
            [t] => Some(*t),
            _ => None,
        };
    }
    match fam_tiers.as_slice() {
        [t] => Some(*t),
        _ => None,
    }
}

/// Live Layer 6 (`tokens`) reading: per live seat's account, pool/wall state, runnable work/reroute, and switch pass log.
fn read_tokens_reading(
    global: &Path,
    seats: &fleetd_seats::SeatsDuty,
    planner: &fleetd_planner::Planner,
    tasks: &fleetd_tasks::Tasks,
    setting: &residentpasses::Setting,
    now: f64,
) -> Result<fleetd_bones::stack_pass::TokensReading, String> {
    use fleetd_bones::stack_pass::{read_switch_pass, Read, TokenSeat, TokensReading};
    use serde_json::Value;
    let (live, records) = seats
        .live_rows_and_records_read()?
        .ok_or_else(|| "the process census did not read complete".to_owned())?;
    let held = planner.resident().held();
    let fallback_settings;
    let planner_settings = match &held.inputs.settings {
        Ok(s) => s,
        Err(_) => {
            fallback_settings = fleetd_planner::settings::Settings::empty();
            &fallback_settings
        }
    };
    let tier_table = load_tier_table(global);
    let open_tasks = tasks.open_rows();
    let mut token_seats = Vec::with_capacity(live.len());
    for (seat, rows) in live {
        let rec = records.get(&seat);
        if rows.is_empty() || rec.is_some_and(|r| {
            ["retired", "archived"].iter().any(|k| r.get(*k).is_some_and(|v| !v.is_null() && v != &Value::Bool(false)))
        }) {
            continue;
        }
        let reg_seat = held.inputs.register.as_ref().ok().and_then(|reg| reg.get(&seat));
        let family = reg_seat
            .and_then(|s| s.family.as_deref().ok())
            .or_else(|| rec.and_then(|r| r.get("family")).and_then(Value::as_str).filter(|f| !f.is_empty()));
        let rec_val = rec
            .cloned()
            .map(Value::Object)
            .or_else(|| reg_seat.and_then(|s| s.record.clone()));
        let wp = rec.and_then(|r| r.get("wall_park")).and_then(Value::as_object);
        let binding = token_binding(
            &rows,
            rec.and_then(|r| r.get("config_home")).and_then(Value::as_str),
            family,
            planner_settings,
        );
        let vendor_wall = || wall_park_state(wp).or_else(|| {
            held.room.stated_seat_walls.get(&seat).map(|&reset_stated| {
                fleetd_bones::stack_pass::PoolState::Walled { since: None, reset_stated }
            })
        });
        let (account_raw, pool) = match binding {
            Read::Unread(why) => (
                Read::Unread(why),
                wall_park_state(wp).map_or_else(|| Read::Unread("process account unread".into()), Read::Known),
            ),
            Read::Known(TokenBinding::Account(acct)) => {
                let raw = Read::Known(acct);
                let pool = token_pool_from_account(&raw, family, wp, &held.room.pools, planner_settings, now);
                (raw, pool)
            }
            Read::Known(TokenBinding::ProxyProvider(prov)) => {
                let want = fleetd_planner::modes::family_word(&prov, planner_settings);
                let fallback_label = format!("proxy:{want}");
                let tier_fams: Vec<&str> = [Some(want.as_str()), Some(prov.as_str()), family].into_iter().flatten().collect();
                let is_tier3 = seat_tier_from_table(&tier_table, &seat, &tier_fams) == Some("always-on");
                if let Some(parked) = vendor_wall() {
                    (Read::Known(fallback_label), Read::Known(parked))
                } else {
                    match &held.room.pools {
                        Err(_) => (Read::Known(fallback_label), Read::Unread("planner pools unread".into())),
                        Ok(pools) => match fleetd_planner::reading::resolve_token_pool(
                            &seat,
                            rec_val.as_ref(),
                            None,
                            Some(&prov),
                            held.room.agy_ambient_account.as_deref(),
                            pools,
                            planner_settings,
                        ) {
                            fleetd_planner::reading::TokenPoolMatch::Matched { pool, account_label } => (
                                Read::Known(account_label.unwrap_or(fallback_label)),
                                pool_state_of(pool, now),
                            ),
                            fleetd_planner::reading::TokenPoolMatch::Unmatched("no pool matches this seat's account")
                                if is_tier3 =>
                            {
                                (Read::Known(format!("tier3:{want}")), Read::Known(fleetd_bones::stack_pass::PoolState::Room))
                            }
                            fleetd_planner::reading::TokenPoolMatch::Unmatched(why) => {
                                (Read::Known(fallback_label), Read::Unread(why.into()))
                            }
                        },
                    }
                }
            }
            Read::Known(TokenBinding::VendorFamily(fam)) => {
                let want = fleetd_planner::modes::family_word(&fam, planner_settings);
                let fallback_label = format!("vendor:{want}");
                let tier_fams: Vec<&str> = [Some(want.as_str()), Some(fam.as_str()), family].into_iter().flatten().collect();
                let is_tier3 = seat_tier_from_table(&tier_table, &seat, &tier_fams) == Some("always-on");
                if let Some(parked) = vendor_wall() {
                    (Read::Known(fallback_label), Read::Known(parked))
                } else {
                    match &held.room.pools {
                        Err(_) => (Read::Known(fallback_label), Read::Unread("planner pools unread".into())),
                        Ok(pools) => match fleetd_planner::reading::resolve_token_pool(
                            &seat,
                            rec_val.as_ref(),
                            None,
                            Some(&fam),
                            held.room.agy_ambient_account.as_deref(),
                            pools,
                            planner_settings,
                        ) {
                            fleetd_planner::reading::TokenPoolMatch::Matched { pool, account_label } => (
                                Read::Known(account_label.unwrap_or(fallback_label)),
                                pool_state_of(pool, now),
                            ),
                            fleetd_planner::reading::TokenPoolMatch::Unmatched("no pool matches this seat's account")
                                if is_tier3 =>
                            {
                                (Read::Known(format!("tier3:{want}")), Read::Known(fleetd_bones::stack_pass::PoolState::Room))
                            }
                            fleetd_planner::reading::TokenPoolMatch::Unmatched(why) => {
                                (Read::Known(fallback_label), Read::Unread(why.into()))
                            }
                        },
                    }
                }
            }
        };
        // The stack prints this field. Keep login addresses inside the producer, as the pool publisher does.
        let account = match account_raw {
            Read::Known(label) => Read::Known(fleetd_planner::credhomes::login_digest(&label)),
            other => other,
        };
        let (has_work, rerouted) = match &open_tasks {
            Ok(rows) => token_work_and_reroute(rows, &seat, now),
            Err(why) => (Read::Unread(why.clone()), Read::Unread("tasks unread".into())),
        };
        token_seats.push(TokenSeat { seat, account, pool, has_work, rerouted });
    }
    let log_file = setting.text("autoswitch.log_file").filter(|s| !s.is_empty()).unwrap_or_else(|| "autoswitch.log".into());
    let switch_last = read_switch_pass(global, &log_file);
    Ok(TokensReading { seats: token_seats, switch_last })
}

/// The memory layer's fold-window leg: each live seat's newest session transcript size (`fleetd_bones::stack_pass::SessionSize`),
/// read from its record's `config_home` and `session` without reading the transcript; a size the metadata refuses is
/// UNKNOWN for that seat, never a guessed number.
fn read_session_sizes(seats: &Arc<fleetd_seats::SeatsDuty>) -> fleetd_bones::stack_pass::Read<Vec<fleetd_bones::stack_pass::SessionSize>> {
    use fleetd_bones::stack_pass::{Read, SessionSize};
    use serde_json::Value;
    let (live, records) = match seats.live_seat_pids_and_shared_records() {
        Ok(Some(pair)) => pair,
        Ok(None) => return Read::Unread("the live seat census did not read complete".into()),
        Err(why) => return Read::Unread(format!("the seat register did not read ({why})")),
    };
    let mut out = Vec::with_capacity(live.len());
    for (seat, rows) in live {
        if rows.is_empty() {
            continue;
        }
        let rec = records.get(&seat).map(Arc::as_ref);
        if rec.is_some_and(|r| ["retired", "archived"].iter().any(|k| r.get(*k).is_some_and(|v| !v.is_null() && v != &Value::Bool(false)))) {
            continue;
        }
        let text = |k: &str| rec.and_then(|r| r.get(k)).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (home, session) = (text("config_home"), text("session"));
        let bytes = match (home, session) {
            (Some(home), Some(session)) => match fleetd_seats::facts::newest_transcript(home, session) {
                Some(path) => match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.file_type().is_file() => Read::Known(meta.len()),
                    Ok(_) => Read::Unread("the session transcript is not a regular file".into()),
                    Err(e) => Read::Unread(format!("the session transcript did not stat ({e})")),
                },
                None => Read::Unread("no session transcript under the seat's config home".into()),
            },
            _ => Read::Unread("the seat record names no config_home and session".into()),
        };
        out.push(SessionSize { seat, session: session.unwrap_or_default().to_owned(), bytes });
    }
    Read::Known(out)
}

/// Live Layer 7 (`comms`) reading: per live seat's wake path (`beacons::wake_path`) and oldest unanswered addressed row.
fn read_comms_seats(
    seats: &fleetd_seats::SeatsDuty,
    beacons: &fleetd_chat::board_beacons::BeaconReader,
    chat: &fleetd_chat::ChatDuty,
    now: f64,
) -> Result<Vec<fleetd_bones::stack_pass::CommsSeat>, String> {
    use fleetd_bones::stack_pass::{CommsSeat, Read};
    let names = live_seat_names(seats)?;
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
    let owed_map = chat.oldest_comms_owed_at(&active_names);
    Ok(names
        .into_iter()
        .map(|seat| {
            let wake = match wake_map.get(&seat).and_then(|o| o.as_ref()) {
                Some((verdict, _)) => Read::Known(verdict.clone()),
                None => Read::Unread("beacon wake path unread".into()),
            };
            let oldest_unanswered_at = if matches!(&wake, Read::Known(w) if w == "RESTING") {
                Read::Known(None)
            } else {
                match owed_map.get(&seat) {
                    Some(Ok(oldest)) => Read::Known(*oldest),
                    Some(Err(why)) => Read::Unread(why.clone()),
                    None => Read::Unread("owed rows unread".into()),
                }
            };
            CommsSeat { seat, wake, oldest_unanswered_at }
        })
        .collect())
}

/// The served front's sources for the stack's layers above the hub (fleetd_bones::stack_pass::layers): the fab client's
/// capacity read, duty 4's land queue metrics, git over the checkout the release follower builds from
/// (`release.follow.repo`) against the release this front runs from, live seats' launch `release_commit` records
/// against that same release, the board's own readers of the NO ANSWER ledger and the owed census cache, and the four
/// Maslow needs/esteem sensors (tokens, comms, memory, esteem).
#[allow(clippy::too_many_arguments)]
fn stack_layer_sources(
    global: &Path,
    state_root: &Path,
    fleet_setting: &residentpasses::Setting,
    keeper: &fleetd_gates::watch::Held,
    fab_home: &Path,
    seats: &Arc<fleetd_seats::SeatsDuty>,
    planner: &Arc<fleetd_planner::Planner>,
    tasks: &Arc<fleetd_tasks::Tasks>,
    chat: &Arc<fleetd_chat::ChatDuty>,
    census_reads: &Arc<fleetd_chat::beaconcensus::SeatsReads>,
    promise: readiness::Sample,
) -> fleetd_bones::stack_pass::layers::Sources {
    use fleetd_bones::stack_pass::layers::{self, source, Census, DefaultOffCensus, OverdueSwitch, RetryRecord, Sources};
    use fleetd_gates::watch::queue_metrics;
    use serde_json::Value;
    let repo = tick::expand(&fleet_setting.text("release.follow.repo").unwrap_or_default(), global);
    let release = phase::own_release_root().and_then(|r| r.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    let routes_global = global.to_path_buf();
    // The routes layer excuses a client socket timeout whose caller the front answered after it: the calls this front
    // recorded, and the identities that name each seat's principal and seat ids.
    let retry_read = fleet_setting.value("stack.routes.retry_read_bytes").as_u64().filter(|b| *b > 0).unwrap_or(8 << 20);
    let retries = std::sync::Mutex::new(RetryRecord::new(recorder::Paths::for_front(global, state_root).folder).with_read_max(retry_read));
    let (ids_root, ids_global) = (state_root.to_path_buf(), global.to_path_buf());
    let identities: std::sync::OnceLock<auth::Identities> = std::sync::OnceLock::new();
    // The land queue's stale-ticket and last-land cures read the same checkout the live and lanes sources do:
    // the queue's tickets name this repository's URL as their dest.
    let land_repo = repo.clone();
    let census_src = fleetd_console::console_board::ConsoleSources::live(global);
    let keeper_main = Arc::clone(keeper);
    let fab_main = fab_home.to_path_buf();
    let off_settings = fleet_setting.clone();
    let meter = readiness::Meter::new(global, &repo, release.clone(), fleet_setting.clone(), promise);
    let seats_for_releases = Arc::clone(seats);
    let seat_release_sha = release.clone();
    let (tokens_global, tokens_seats, tokens_planner, tokens_tasks, tokens_setting) = (
        global.to_path_buf(),
        Arc::clone(seats),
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
    let sizes_seats = Arc::clone(seats);
    fn why(v: &Value) -> String { v.get("why").and_then(Value::as_str).unwrap_or("unread").to_owned() }
    Sources {
        fab: Some(layers::fab_client()),
        fab_bind: Some(layers::fabbind_probe(global.to_path_buf())),
        land: Some(source(move |_, now| {
            queue_metrics::collect_queue_metrics_in(
                &queue_metrics::resolve_queue_dir(),
                now,
                queue_metrics::DEFAULT_MAX_RUNS_BYTES,
                (!land_repo.as_os_str().is_empty()).then_some(&land_repo),
            )
            .map(|m| queue_metrics::stack_reading(&m))
        })),
        main: Some(source(move |_, now| {
            fleetd_gates::watch::views::stack_main_reading(&keeper_main, &fab_main, now)
        })),
        // A front not running from an installed release has no release commit to measure: the layer says so.
        live: Some(match release {
            Some(r) => layers::git_live(repo.clone(), r),
            None => source(|_, _| Err("this front runs from no installed release, so no release commit to measure".to_owned())),
        }),
        seat_releases: Some(source(move |_, _| {
            read_seat_releases(&seats_for_releases, seat_release_sha.as_deref())
        })),
        routes: Some(source(move |_, now| {
            let v = fleetd_console::console_board::unanswered_at(&routes_global, now);
            let ids_of = |seat: &str| {
                let ids = identities.get_or_init(|| auth::Identities::at(&ids_root, &ids_global));
                ids.by_name(seat).map_or_else(Vec::new, |id| std::iter::once(id.principal_id.clone()).chain(id.seat_id.clone()).collect())
            };
            layers::routes_reading(&v, &mut retries.lock().unwrap_or_else(|e| e.into_inner()), ids_of, now)
        })),
        tokens: Some(source(move |_, now| {
            read_tokens_reading(&tokens_global, &tokens_seats, &tokens_planner, &tokens_tasks, &tokens_setting, now)
        })),
        comms: Some(source(move |_, now| {
            read_comms_seats(&comms_seats, &comms_beacons, &comms_chat, now)
        })),
        memory: Some(source(move |s, now| {
            Ok(fleetd_bones::stack_pass::read_memory(&memory_global, &s.needs, 1 << 20, now))
        })),
        session_sizes: Some(source(move |_, _| Ok(read_session_sizes(&sizes_seats)))),
        esteem: Some(source(move |_, _| {
            Ok(fleetd_bones::stack_pass::read_esteem(&esteem_global, 1 << 20))
        })),
        settings_owed: Some(layers::git_settings_owed(repo.clone())),
        lanes: Some(layers::git_lanes(repo)),
        census: Some(source(move |_, now| {
            let v = fleetd_console::console_board::census_at(&census_src, now);
            let finished = v.get("finished_epoch").and_then(Value::as_f64).ok_or_else(|| why(&v))?;
            let count = |k: &str| v.pointer(&format!("/totals/{k}")).and_then(Value::as_u64);
            Ok(Census {
                finished,
                stale_vs_main: v.get("stale_vs_main").and_then(Value::as_bool).unwrap_or(false),
                owed: count("still_owed"),
                abandoned_lanes: count("abandoned_lanes"),
                source: v.get("basis").and_then(Value::as_str).unwrap_or("the owed census cache").to_owned(),
            })
        })),
        default_off: Some(source(move |_, now| {
            off_settings.off_census(now).map(|c| DefaultOffCensus {
                switches: c.switches,
                readiness: Some(meter.read(&c, now)),
                overdue: c
                    .overdue
                    .into_iter()
                    .map(|r| OverdueSwitch { product: r.product, key: r.key, why: r.why })
                    .collect(),
                source: c.source,
            })
        })),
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
        if let Ok(members) = register.members() {
            names.extend(members.keys().cloned());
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

fn pane_scopes(seats: &fleetd_seats::SeatsDuty) -> fleetd_bones::stack_pass::births::PaneCensus {
    use fleetd_bones::stack_pass::births::PANE_SCOPE;
    let census = seats.walk_census();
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

fn escalation_at(fleet_home: std::path::PathBuf, fab_home: std::path::PathBuf) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
    let tree = phase::own_release_root();
    Arc::new(move || fleetd_gates::keeper::escalation::lead(&fleet_home, &fab_home, tree.as_deref()))
}

fn bnw(
    bones: &fleetd_bones::Bones,
    tasks: &Arc<fleetd_tasks::Tasks>,
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    fab_home: Option<&Path>,
) -> Result<(), String> {
    // Read through the resident's settings reader so an override that does not decode leaves the defaults.
    let task_settings = fleetd_tasks::settings::Settings::from_values(&fleetd_tasks::resident::values(global));
    let inputs = task_settings
        .as_ref()
        .map(|st| {
            let mut paths = vec![global.join(&st.ledger_file)];
            if let Ok(union) = fleetd_tasks::union::Paths::of(st) {
                paths.extend([union.ledger, union.routes]);
            }
            paths
        })
        .unwrap_or_default();
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || fold.task_rows(&fleetd_tasks::settings::Settings::load(&root)?));
    let said = fleetd_bones::bnw::mount(bones, rows, inputs, landtell::bones(chat_dir, state_root)).map_err(|e| format!("duty 5 bnw: {e}"))?;
    fleetd_bones::heal::mount(bones, landtell::bones(chat_dir, state_root), escalation(global), heal_door(global)).map_err(|e| format!("duty 5 heal: {e}"))?;
    fleetd_bones::loops::mount_pulse(bones, Some(said)).map_err(|e| format!("duty 5 pulse: {e}"))?;
    let (place, git) = threads_git(bones, global, fab_home);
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

/// Seconds a keeper record counts as a reading: `bones.retain_days`, bounded as duty 4's watch bounds it
/// (fleetd-gates watch.rs `Conf::read`: a day at least, ninety at most), so the front and the keeper agree on when a
/// record is stale. A malformed value was refused at the settings read, and this falls back to the shipped week.
fn keeper_retain_s(days: Option<&serde_json::Value>) -> f64 {
    // The keeper's own default and bounds, as its catalog ships them.
    const DEFAULT_DAYS: f64 = 7.0;
    const MIN_DAYS: f64 = 1.0;
    const MAX_DAYS: f64 = 90.0;
    const SECONDS_A_DAY: f64 = 86_400.0;
    days.and_then(serde_json::Value::as_f64).unwrap_or(DEFAULT_DAYS).clamp(MIN_DAYS, MAX_DAYS) * SECONDS_A_DAY
}

/// The lead's hourly row's trunk read: the checkout `keeper::escalation::measured_repo` resolves (`land.meter.repo`, else
/// `keeper_lag.repo`, else this release's home repository) at the keeper's own `keeper_lag.trunk_ref`, each resolved when
/// the tick reads, through fleetd-gates' bounded git (`keeper_lag.git_timeout_s`). Nothing measured is an error the row
/// names as unread, never a trunk where every cited path is absent.
fn planlead_trunk(global: &Path) -> fleetd_planner::planlead::Trunk {
    let global = global.to_path_buf();
    Arc::new(move |paths: &[String]| {
        let (fleet_home, _) = fleetd_gates::land::duty::homes(&global);
        let repo = fleetd_gates::keeper::escalation::measured_repo(&fleet_home, phase::own_release_root().as_deref())
            .ok_or("no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository)")?;
        let values = fleetd_tasks::resident::values(&global);
        let trunk_ref = values.get("keeper_lag.trunk_ref").and_then(serde_json::Value::as_str)
            .filter(|r| !r.is_empty()).unwrap_or("refs/remotes/origin/main").to_owned();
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

fn threads_git(bones: &fleetd_bones::Bones, global: &Path, fab_home: Option<&Path>) -> (Option<fleetd_bones::threads::WhereFn>, Option<fleetd_bones::threads::GitFn>) {
    let (fleet_home, default_fab) = fleetd_gates::land::duty::homes(global);
    let fab_home = fab_home.map(Path::to_owned).unwrap_or(default_fab);
    let tree = phase::own_release_root();
    let Some(repo) = fleetd_gates::keeper::escalation::measured_repo(&fleet_home, tree.as_deref()) else {
        return (None, None);
    };
    // The front's settings, read through its catalog as every other front setting is, for the git bound
    // `keeper_lag.git_timeout_s` (default 60, 5..600): a malformed value was refused by name at start, never silently
    // defaulted; unread settings keep the shipped default.
    let settings = crate::settings::Settings::read(global).map_or_else(|_| crate::settings::Settings::defaults(), |(s, _)| s);
    let values = fleetd_tasks::resident::values(global);
    // The keeper's own trunk ref (`keeper_lag.trunk_ref`), so threads reads the same main the keeper judges; its
    // shipped default when the setting names none.
    let trunk_ref = values
        .get("keeper_lag.trunk_ref")
        .and_then(serde_json::Value::as_str)
        .filter(|r| !r.is_empty())
        .unwrap_or("refs/remotes/origin/main")
        .to_owned();
    // The keeper's own record (keeper/state.rs `keeper_record`: the same keyed project dir the land records under),
    // never the landfast dir beneath it: `trunk-keeper.json` and its `flakes.jsonl` sit in `.state/`, beside it. A
    // record the keeper last wrote past `bones.retain_days` is not a reading, and binds no record at all.
    let retain_s = keeper_retain_s(bones.settings().raw("bones.retain_days"));
    // Recheck at read time: the keeper may stop or resume while the front stays mounted.
    let place: fleetd_bones::threads::WhereFn = Arc::new(move || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let keeper_record = fleetd_gates::keeper::escalation::keeper_record(Some(&fab_home), &fleet_home, &repo, now, retain_s)
            .ok_or_else(|| format!("the trunk keeper has no record for {} in the last {} days, so no keeper record is read", repo.display(), retain_s / 86_400.0))?;
        Ok(fleetd_bones::threads::Place { repo: repo.clone(), trunk_ref: trunk_ref.clone(), keeper_record })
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

/// Per-seat light lane census over an already-read seat name list (shared by `light_lane_census` and `lane-spawn`
/// so `lane-spawn` reads the seat register once per tick instead of twice).
fn light_lane_rows_for_names(
    root: &Path,
    running: &std::sync::OnceLock<fleetd_planner::RunningReader>,
    names: &[&str],
    now: f64,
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
            let memo = fleetd_planner::pace::memo_path(&dir, seat);
            match fleetd_tasks::lane_census::session_from_memo(&memo, seat, now, memo_s, max) {
                Ok(session) => {
                    let (rows, why) = fleetd_tasks::lane_census::seat_rows(session.as_ref(), seat, now, &knobs, false, &verdicts);
                    (seat.to_owned(), Some(rows), why)
                }
                Err(why) => (seat.to_owned(), None, Some(why)),
            }
        })
        .collect())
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
        light_lane_rows_for_names(&root, &running, &names, now)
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

/// Row-level recovery-digest filter for composed `fleetd-front`:
/// - suppresses answered `idle-seat-cap/...` wake DMs (`done` or `blocked` in chat acks), and
/// - suppresses `lane-owing/<seat>@<since>` recovery DMs when `width` already holds a confirmed
///   recipient receipt for the same seat + task row within `capacity.owing_retell_s`, while
///   preserving recovery on undelivered first post, changed task, unknown receipt, or expired window.
pub fn recovery_skip(
    store: fleetd_chat::store::ChatStore,
    width: Option<Arc<fleetd_planner::width::Width>>,
) -> fleetd_actuators::obligation_digest::ObligationFilter {
    let acks = fleetd_tasks::resident::idleseat::BlockerAcks::from_store(store);
    Arc::new(move |ob: &serde_json::Value, now: std::time::SystemTime| {
        let owner = ob.get("owner").and_then(serde_json::Value::as_str).unwrap_or("").trim();
        let id = ob.get("id").and_then(serde_json::Value::as_str).unwrap_or("");
        if id.starts_with(fleetd_bones::seat_passes::lifecycle::IDLE_SEAT_CAP_PREFIX) {
            return acks.obligation_answered(owner, id);
        }
        if id.starts_with(fleetd_bones::lane_passes::LANE_OWING_PREFIX) {
            let Some(w) = width.as_ref() else {
                return Ok(false);
            };
            let why = ob.get("why").and_then(serde_json::Value::as_str).unwrap_or("");
            let now_s = fleetd_bones::kernel::secs(now);
            return Ok(w.owing_receipt_covers(owner, id, why, now_s));
        }
        Ok(false)
    })
}

/// Resolve `land.queue_door` from the fab settings product (never fleet), enforcing that an explicit empty value
/// switches the door off and that every path component stays inside the checkout (real directories, regular file, no symlink).
fn resolve_autoqueue_door(repo: &Path, setting: &residentpasses::Setting) -> Result<PathBuf, String> {
    let door = match setting.found_fab("land.queue_door") {
        Some(serde_json::Value::String(d)) if d.trim().is_empty() => {
            return Err("land.queue_door is explicitly empty: the queue door is off, nothing queued".to_owned());
        }
        Some(serde_json::Value::String(d)) => d,
        _ => "scripts/land".to_owned(),
    };
    let rel = Path::new(&door);
    if rel.is_absolute()
        || !rel.components().all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("land.queue_door {door:?} must be checkout-relative with no '..'"));
    }
    let mut cur = repo.to_path_buf();
    let mut comps = rel.components().peekable();
    while let Some(comp) = comps.next() {
        cur.push(comp);
        let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
            format!("the land door {} is not a regular file in the measured checkout {}", repo.join(rel).display(), repo.display())
        })?;
        if comps.peek().is_some() {
            if !meta.is_dir() {
                return Err(format!("the land door {} traverses a non-directory component {} in the measured checkout {}", repo.join(rel).display(), cur.display(), repo.display()));
            }
        } else if !meta.is_file() {
            return Err(format!("the land door {} is not a regular file in the measured checkout {}", cur.display(), repo.display()));
        }
    }
    Ok(cur)
}

/// Read open ticket files from `tickets_dir`, ignoring `NotFound` races from concurrent ticket renames/removals while
/// still failing closed on permission, I/O, or UTF-8 errors.
fn read_autoqueue_tickets(tickets_dir: &Path) -> Result<Vec<String>, String> {
    let mut texts = Vec::new();
    match std::fs::read_dir(tickets_dir) {
        Ok(rd) => {
            for e in rd {
                let e = e.map_err(|e| format!("the land queue's tickets did not read: {e}"))?;
                let ticket_path = e.path();
                match fleetd_infra::fs::read_regular(&ticket_path) {
                    Ok(bytes) => {
                        let t = String::from_utf8(bytes).map_err(|_| format!("ticket {} is not UTF-8", ticket_path.display()))?;
                        texts.push(t);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(format!("ticket {} did not read: {err}", ticket_path.display())),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("the land queue's tickets did not read: {e}")),
    }
    Ok(texts)
}

/// Build the `bash <script> --queue <tip>` command the resident auto-queue pass runs through the checkout's land door.
/// Pairs `FLEET_HOME` with `FAB_HOME` from `fleetd_gates::land::duty::homes` so `scripts/land`'s fail-closed guard
/// (`FLEET_HOME` set without `FAB_HOME`) never rejects the child when `fleetd` itself runs with only `FLEET_HOME`, and
/// disables interactive git prompts.
fn autoqueue_land_cmd(
    script: &Path,
    repo: &Path,
    tip: &str,
    queue_dir: &Path,
    seat: &str,
    fleet_home: &Path,
    fab_home: &Path,
) -> std::process::Command {
    let mut cmd = std::process::Command::new("bash");
    cmd.arg(script)
        .args(["--queue", tip])
        .current_dir(repo)
        .env("LAND_QUEUE_DIR", queue_dir)
        .env("FLEET_CHAT_NAME", seat)
        .env("FLEET_SEAT", seat)
        .env("LAND_QUEUE_WAIT_S", "240")
        .env("FLEET_HOME", fleet_home)
        .env("FAB_HOME", fab_home)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    cmd
}

/// Duty 8's resident jobs on duty 5's clock (fleetd_tasks::resident), over the readers this composition binds: the task union (as the BNW watch reads it, woken by its ledgers and route index), and duty 9's machine post for each wake.
#[allow(clippy::too_many_arguments)]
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
    width_half: Option<fleetd_tasks::resident::idleseat::Half>,
) -> Result<fleetd_bones::outbound::LastRows, String> {
    let chat_dir = chat.store().chat_dir.as_path();
    // Read through the resident's settings reader so an override that does not decode leaves the defaults.
    let task_settings = fleetd_tasks::settings::Settings::from_values(&fleetd_tasks::resident::values(global));
    let inputs = task_settings
        .as_ref()
        .map(|st| {
            let mut paths = vec![global.join(&st.ledger_file)];
            if let Ok(union) = fleetd_tasks::union::Paths::of(st) {
                paths.extend([union.ledger, union.routes]);
            }
            paths
        })
        .unwrap_or_default();
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || fold.task_rows(&fleetd_tasks::settings::Settings::load(&root)?));
    let placer_lanes = Arc::clone(&light_census);
    let census: fleetd_tasks::resident::laneend::LaneRead = Arc::new(move || {
        let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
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
        let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let names: Vec<&str> = records.keys().map(String::as_str).collect();
        let rows = light_lane_rows_for_names(&spawn_root, &spawn_running, &names, now)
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
            let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            fleetd_planner::reading::headroom_at(&root, now)
        })
    };
    let placer_headroom = Arc::clone(&headroom);
    let rows_assigned = Arc::clone(&rows);
    let (rows_clock, facts_clock, headroom_clock) = (Arc::clone(&rows), Arc::clone(&facts), Arc::clone(&headroom));
    let rows_owner_wait = Arc::clone(&rows);
    let blocker_acks = fleetd_tasks::resident::idleseat::BlockerAcks::from_store(chat.store().clone());
    fleetd_tasks::resident::idleseat::mount_with_acks(
        bones,
        facts,
        rows,
        headroom,
        Arc::clone(&tell),
        width_half,
        None,
        Some(blocker_acks),
    )
    .map_err(|e| format!("duty 8 idle-seat: {e}"))?;
    {
        let seat_duty = Arc::clone(seats);
        let seat_facts: fleetd_tasks::resident::lanecap::Seats = Arc::new(move || {
            let records = seat_duty.records_and_verdicts()?;
            Ok(records
                .into_iter()
                .map(|(name, (rec, verdict))| {
                    let family = rec.get("family").and_then(serde_json::Value::as_str).map(str::to_owned);
                    (name, fleetd_tasks::resident::lanecap::SeatFacts { verdict, family })
                })
                .collect())
        });
        let modes_root = global.to_path_buf();
        let modes_cell = Arc::clone(&planner_cell);
        let modes: fleetd_tasks::resident::lanecap::Modes = Arc::new(move |now| {
            let held = modes_cell.get().map(|planner| planner.resident().held());
            let sample = fleetd_planner::resident::modes_sample_for_tick(held.as_deref(), &modes_root, now);
            promise_sample.record(now, sample.as_ref().ok().and_then(|(modes, live)| live.map(|until| (modes, until))));
            let (got, _) = sample.map_err(|_| "the capacity modes did not read".to_string())?;
            Ok(got.into_iter().map(|(key, m)| (key, m.mode, m.lanes)).collect())
        });
        let pace_cell = Arc::clone(&planner_cell);
        let pace: fleetd_tasks::resident::lanecap::Pace = Arc::new(move || {
            let Some(planner) = pace_cell.get() else { return std::collections::BTreeMap::new() };
            let held = planner.resident().held();
            let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            fleetd_planner::pace::seat_shares(&held.pace.held, now, &held.knobs)
        });
        fleetd_tasks::resident::lanecap::mount(bones, global, seat_facts, modes, pace).map_err(|e| format!("duty 8 lane-capacity: {e}"))?;
    }
    let freeze = fleetd_tasks::resident::values(global).get("proxy.freeze_record_dir").and_then(serde_json::Value::as_str).unwrap_or(fleetd_seats::facts::FREEZE_RECORD_DIR).to_owned();
    let assigned = fleetd_tasks::resident::idleassigned::Binds {
        seats: Arc::clone(seats),
        rows: rows_assigned,
        chat: fleetd_chat::store::ChatStore::new(chat_dir, global),
        freeze_dir: freeze,
    };
    fleetd_tasks::resident::idleassigned::mount(bones, global, assigned).map_err(|e| format!("duty 8 idle-assigned: {e}"))?;
    // Use the same wake plane as chat.wait for both the first-pass seed and later one-shot arms.
    // Neither a follow monitor nor a historical waiter epoch is an idle helper. Pane delivery stays unbound.
    let plane = Arc::downgrade(chat.wake());
    let (record, register) = (Arc::clone(tasks), Arc::clone(seats));
    let (mark, close) = fleetd_tasks::resident::helperpool::writers(Arc::clone(tasks));
    let record_file = task_settings
        .as_ref()
        .map_or_else(|_| global.join("follow.jsonl"), |st| global.join(&st.ledger_file));
    let follow_ledger = record_file.clone();
    fleetd_tasks::resident::goalround::mount(bones, Arc::clone(tasks)).map_err(|e| format!("duty 8 goal rounds: {e}"))?;
    let binds = fleetd_tasks::resident::helperpool::Binds {
        record: Arc::new(move |keep: &fleetd_tasks::Keep<'_>| record.rows_where(keep)),
        record_file,
        members: Arc::new(move || register.records()),
        waiting: Arc::new(move |seat| plane.upgrade().is_some_and(|p| p.parked_once(seat))),
        mark,
        close,
        tell,
    };
    let pool = fleetd_tasks::resident::helperpool::mount(bones, global, binds).map_err(|e| format!("duty 8 helper-pool: {e}"))?;
    tasks.with_pool_reader(pool.reader());
    chat.wake().on_wait(pool.wait_listener(bones));
    let register = Arc::clone(seats);
    let names_setting = setting.clone();
    let names: fleetd_tasks::resident::lanefill::Names = Arc::new(move |families: &[String]| {
        let records = register.records().unwrap_or_default();
        let headless = names_setting.found(LANEFILL_HEADLESS_SEATS);
        records.into_iter().filter(|(seat, rec)| {
            let word = |k: &str| rec.get(k).and_then(serde_json::Value::as_str).unwrap_or_default().to_lowercase();
            words_seat_on(headless.clone(), seat)
                || (fleetd_seats::recipe::turn_source(&word("harness")) == fleetd_seats::recipe::TURN_DRIVER
                    && families.iter().any(|pat| fleetd_bones::lane_passes::fnmatch_case(pat, &word("family"))))
        }).map(|(seat, _)| seat).collect()
    });
    let (lf_root, lf_tasks, lf_running, lf_setting) = (
        global.to_path_buf(),
        Arc::clone(tasks),
        Arc::clone(&lane_running),
        setting.clone(),
    );
    let read: fleetd_tasks::resident::lanefill::Read = Arc::new(move |seat: &str, now: f64| {
        let ask_re = lf_setting
            .text("owner_asks.ask_pattern")
            .and_then(|pat| regex_lite::Regex::new(&pat).ok());
        let mut doc = lanefill_read_seat(&lf_root, seat, now, &lanefill_planner, &lf_running, &lf_tasks, ask_re.as_ref());
        doc["headless_helpers"] = serde_json::json!(words_seat_on(lf_setting.found(LANEFILL_HEADLESS_SEATS), seat));
        doc
    });
    let (lead_seats, lead_setting) = (Arc::clone(seats), setting.clone());
    let lead: fleetd_tasks::resident::lanefill::Lead = Arc::new(move |seat: &str| {
        let record = lead_seats.records()?.remove(seat).unwrap_or_default();
        Ok(lead_seats.lead_for(&record, &|key| lead_setting.found(key)))
    });
    let (launch_seats, alive_seats) = (Arc::clone(seats), Arc::clone(seats));
    let launch: fleetd_tasks::resident::lanefill::Launch = Arc::new(move |seat: &str, row: &str| {
        fleetd_seats::duty::launch_headless_helper(launch_seats.as_ref(), seat, row)
    });
    let alive: fleetd_tasks::resident::lanefill::Alive = Arc::new(move |handle: &str| {
        fleetd_seats::duty::headless_helper_alive(alive_seats.as_ref(), handle)
    });
    let fill = fleetd_tasks::resident::lanefill::Binds { names, read, waker: None, tell: landtell::bones(chat_dir, state_root), lead, launch: Some(launch), alive: Some(alive) };
    fleetd_tasks::resident::lanefill::mount(bones, global, fill).map_err(|e| format!("duty 8 lane-fill: {e}"))?;
    {
        let (aq_fleet, aq_fab) = fleetd_gates::land::duty::homes(global);
        let aq_measured = fleetd_gates::keeper::escalation::measured_repo(&aq_fleet, phase::own_release_root().as_deref());
        let q_measured = aq_measured.clone();
        let r_measured = aq_measured.clone();
        let s_measured = aq_measured.clone();
        let surfaces: fleetd_tasks::resident::autoqueue::Surfaces = Arc::new(move |seats: &[String]| {
            let Some(repo) = s_measured.as_ref() else { return Err("no measured checkout: land.autoqueue_seats reads no repository".to_owned()) };
            let git = |args: &[&str]| -> Result<String, String> {
                let ran = fleetd_gates::land::git::run(repo, args, std::time::Duration::from_secs(30), &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
                if ran.code == 0 { Ok(ran.out) } else { Err(format!("git {}: {}", args.join(" "), ran.said(160))) }
            };
            // The ownership and the lane refs come from fleet's own records: fab's job list (`serves.seat`/`serves.lane`,
            // tip, kind, state, exit code) and one for-each-ref of the lane refs; a tip's commits are ONE
            // `git log origin/main..<tip>` per owned green tip (never a spawn per lane ref, never a message trailer).
            let jobs: Vec<serde_json::Value> = fleetd_gates::watch::projectlands::fab_cli(repo, &["job", "list", "--limit", "200"])
                .and_then(|raw| match serde_json::from_str::<serde_json::Value>(&raw) { Ok(serde_json::Value::Array(rows)) => Some(rows), _ => None })
                .ok_or_else(|| "fab job list did not answer from the measured checkout (no binding or no grant)".to_owned())?;
            let by_tip = fleetd_tasks::resident::autoqueue::lane_refs_by_tip(&git)?;
            fleetd_tasks::resident::autoqueue::lane_surfaces(seats, &jobs, &by_tip, &git)
        });
        let q_setting = setting.clone();
        let queue: fleetd_tasks::resident::autoqueue::QueueDoor = Arc::new(move |seat: &str, _lane: &str, tip: &str| {
            let Some(repo) = q_measured.as_ref() else { return Err("no measured checkout: no land door to queue through".to_owned()) };
            let queue_dir = fleetd_gates::watch::queue_metrics::resolve_queue_dir();
            let script = resolve_autoqueue_door(repo, &q_setting)?;
            let mut cmd = autoqueue_land_cmd(&script, repo, tip, &queue_dir, seat, &aq_fleet, &aq_fab);
            let got = fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(300)).map_err(|e| format!("land door did not run: {e}"))?;
            let out = format!("{}{}", got.out_text(), got.err_text());
            fleetd_tasks::resident::autoqueue::queue_answer(got.code(), &out, Some(tip))
        });
        let read_repo = r_measured;
        let read: fleetd_tasks::resident::autoqueue::Read = Arc::new(move || {
            let mut jobs: Vec<serde_json::Value> = Vec::new();
            if let Some(repo) = read_repo.as_ref() {
                let raw = fleetd_gates::watch::projectlands::fab_cli(repo, &["job", "list", "--limit", "200"])
                    .ok_or_else(|| "fab job list did not answer from the measured checkout (no binding or no grant)".to_owned())?;
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(serde_json::Value::Array(rows)) => jobs = rows,
                    _ => return Err("fab job list's answer did not parse".to_owned()),
                }
            }
            let queue_dir = fleetd_gates::watch::queue_metrics::resolve_queue_dir();
            let texts = read_autoqueue_tickets(&queue_dir.join("tickets"))?;
            let queued = fleetd_bones::threads::queue_index(texts.iter().map(String::as_str));
            let mut land_runs = Vec::new();
            match fleetd_infra::fs::read_regular(&queue_dir.join("land_runs.jsonl")) {
                Ok(bytes) => {
                    let text = String::from_utf8(bytes).map_err(|_| "land_runs.jsonl is not UTF-8".to_owned())?;
                    for (i, line) in text.lines().rev().take(4000).enumerate() {
                        if line.trim().is_empty() { continue; }
                        let v = serde_json::from_str::<serde_json::Value>(line)
                            .map_err(|e| format!("land_runs.jsonl row {i} from the tail did not parse: {e}"))?;
                        land_runs.push(v);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("land_runs.jsonl did not read: {e}")),
            }
            Ok(fleetd_tasks::resident::autoqueue::Snapshot { jobs, queued, land_runs })
        });
        let aq_tell: fleetd_tasks::resident::Tell = landtell::bones(chat_dir, state_root);
        let aq_setting = setting.clone();
        let fab_setting: fleetd_tasks::resident::autoqueue::Setting = Arc::new(move |key: &str| aq_setting.found_fab(key));
        // The tips a second seat agreed to that have no ticket: asked of their author, then of the lead the author's record
        // names (else the host's escalation seat).
        let (owed_seats, owed_setting, owed_chat) = (Arc::clone(seats), setting.clone(), chat_dir.to_path_buf());
        let owed_lead = escalation_lead(global);
        let owed_said = Arc::new(std::sync::Mutex::new(land_autoland::SaidAgreed::default()));
        land_autoland::publish_said(&owed_said);
        let agreed: fleetd_tasks::resident::agreedowed::Agreed = Arc::new(move |since: f64, landed_pct: f64| {
            let Some(repo) = aq_measured.as_ref() else { return Ok(Vec::new()) };
            let now_named = owed_seats.current_name_of();
            let name_now = |seat: &str| now_named(seat).and_then(Result::ok).unwrap_or_else(|| seat.to_owned());
            let held: Vec<String> = match owed_setting.found_fab("land.held_refs") {
                Some(serde_json::Value::Array(a)) => a.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect(),
                Some(serde_json::Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
                _ => Vec::new(),
            };
            let queue_dir = fleetd_gates::watch::queue_metrics::resolve_queue_dir();
            let mut said = owed_said.lock().unwrap_or_else(|p| p.into_inner());
            let mut tips = land_autoland::agreed_without_ticket(&mut said, &land_autoland::OwedInputs {
                repo, chat_dir: &owed_chat, queue_dir: &queue_dir, held_refs: &held, since: since as i64, landed_pct, name_now: &name_now,
            })?;
            let records = owed_seats.records().map_err(|e| format!("the seat register did not read ({e})"))?;
            let host = owed_lead()?;
            for tip in &mut tips {
                let named = tip
                    .author
                    .as_ref()
                    .and_then(|a| records.get(a))
                    .and_then(|r| r.get("lead"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|l| !l.is_empty())
                    .map(&name_now);
                tip.lead = named.or_else(|| host.clone()).filter(|l| !l.is_empty() && tip.author.as_ref() != Some(l));
            }
            Ok(tips)
        });
        let binds = fleetd_tasks::resident::autoqueue::Binds { surfaces, read, queue, tell: aq_tell, setting: fab_setting, agreed: Some(agreed) };
        fleetd_tasks::resident::autoqueue::mount(bones, global, binds).map_err(|e| format!("duty 8 auto-queue: {e}"))?;
    }
    let retry_configured = Arc::clone(&owner_notifier);
    let retry_push = Arc::clone(&owner_notifier);
    fleetd_tasks::resident::pushretry::mount(
        bones,
        global,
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
    {
        let placer_seats = Arc::clone(seats);
        let seat_facts: fleetd_tasks::resident::placer::SeatFacts = Arc::new(move || {
            let records = placer_seats.records()?;
            Ok(records.into_iter().map(|(seat, rec)| {
                (seat, rec.get("role").and_then(serde_json::Value::as_str).filter(|r| !r.is_empty()).map(str::to_owned))
            }).collect())
        });
        let placer_census = Arc::clone(&placer_lanes);
        let lanes: fleetd_tasks::resident::placer::LaneRead = Arc::new(move |seat: &str, now: f64| {
            let mut read = placer_census(Some(seat), now)?;
            let (_, rows, why) = read.pop().ok_or_else(|| format!("the census names no row for {seat}"))?;
            match why {
                Some(why) => Err(why),
                None => Ok(rows.unwrap_or_default()),
            }
        });
        let headroom_map = Arc::clone(&placer_headroom);
        let seats_headroom: fleetd_tasks::resident::placer::Headroom = Arc::new(move || headroom_map());
        let capacity_root = global.to_path_buf();
        let declared: fleetd_tasks::resident::placer::Declared = Arc::new(move |seat: &str| {
            let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
            let inputs = fleetd_planner::capacity::Inputs::load(&capacity_root, now);
            let cap = inputs.limit(seat).map_err(|raised| raised.text)?;
            Ok(match cap.lanes() {
                Some(n) => n as i64,
                None if matches!(cap.limit, fleetd_planner::capacity::Limit::Uncapped) => -1,
                None => return Err(format!("{seat}'s lane cap is not a lane count ({})", cap.source)),
            })
        });
        let sensor_root = global.to_path_buf();
        let sensor_age: fleetd_tasks::resident::placer::SensorAge = Arc::new(move || {
            fleetd_tasks::settings::Settings::from_values(&fleetd_tasks::resident::values(&sensor_root))
                .ok()
                .map(|st| st.places_sensor_max_age_s)
        });
        let binds = fleetd_tasks::resident::placer::Binds {
            lanes,
            seats: seat_facts,
            headroom: seats_headroom,
            declared,
            tell: landtell::bones(chat_dir, state_root),
            sensor_age_s: Some(sensor_age),
        };
        fleetd_tasks::resident::placer::mount(bones, Arc::clone(tasks), binds).map_err(|e| format!("duty 8 placer: {e}"))?;
    }
    fleetd_tasks::resident::follows::mount(bones, follow_ledger).map_err(|e| format!("duty 8 follow tail: {e}"))?;
    let seats_for_asks = Arc::clone(seats);
    let ask_seats: fleetd_tasks::resident::asks::SeatNames = Arc::new(move || {
        seats_for_asks.records().unwrap_or_default().into_iter().filter_map(|(k, v)| v.get("error").is_none().then_some(k)).collect()
    });
    let (fleet_home, _) = fleetd_gates::land::duty::homes(global);
    let measured = fleetd_gates::keeper::escalation::measured_repo(&fleet_home, phase::own_release_root().as_deref());
    let tell = landtell::bones(chat_dir, state_root);
    let stalled_roster = Arc::clone(seats);
    let verdicts: fleetd_tasks::resident::stalled_lanes::Verdicts = Arc::new(move |names| {
        let records = stalled_roster.records().unwrap_or_default();
        let registered: Vec<_> = names.iter()
            .filter(|name| records.get(*name).is_some_and(|r| !r.contains_key("error")))
            .cloned().collect();
        if registered.is_empty() {
            return Default::default();
        }
        stalled_roster.verdicts(&registered)
    });
    // The snapshot's v1 seat field carries no holder proof the front can verify. Until a trusted
    // attribution reader is bound, leave delivery closed even when the tick is enabled.
    fleetd_tasks::resident::stalled_lanes::mount(bones, state_root, verdicts, None, Arc::clone(&tell))
        .map_err(|e| format!("duty 8 stalled lanes: {e}"))?;
    fleetd_tasks::resident::saiddone::mount(bones, global, Arc::clone(&tell))
        .map_err(|e| format!("duty 8 said-done: {e}"))?;
    let asks = fleetd_tasks::resident::asks::mount(
        bones,
        fleetd_tasks::resident::asks::Binds {
            chat_dir: chat_dir.to_path_buf(),
            repo: measured.clone(),
            seats: Some(ask_seats),
            tell,
        },
    )
    .map_err(|e| format!("duty 8 asks: {e}"))?;
    let lead_tasks = Arc::clone(tasks);
    fleetd_tasks::resident::rowclock::mount(
        bones,
        fleetd_tasks::resident::rowclock::Binds {
            rows: rows_clock,
            repo: measured,
            lead: Arc::new(move |project: &str| lead_tasks.project_lead(project)),
            seats: facts_clock,
            headroom: headroom_clock,
            tell: landtell::bones(chat_dir, state_root),
        },
    )
    .map_err(|e| format!("duty 8 row-first-commit: {e}"))?;
    // An owner-ask row waiting on the owner's own move that goes late tells its project's lead once (On You's "waiting on
    // you"): the same rows and lead lookup the first-commit clock reads, the same keyed delivery.
    let (owner_rows, owner_lead) = (rows_owner_wait, Arc::clone(tasks));
    fleetd_tasks::resident::ownerwait::mount(
        bones,
        fleetd_tasks::resident::ownerwait::Binds {
            rows: owner_rows,
            lead: Arc::new(move |project: &str| owner_lead.project_lead(project)),
            tell: landtell::bones(chat_dir, state_root),
        },
    )
    .map_err(|e| format!("duty 8 owner-wait: {e}"))?;
    tasks.with_asks_reader(asks.reader());
    Ok(asks.last_rows())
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

/// The setting naming seats that allow lanefill Start (a headless helper), `<seat>=on|off` words; off by default.
const LANEFILL_HEADLESS_SEATS: &str = "lanefill.headless_seats";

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

fn lanefill_read_seat(
    root: &Path,
    seat: &str,
    now: f64,
    planner_lock: &std::sync::OnceLock<Arc<fleetd_planner::Planner>>,
    lane_running: &std::sync::OnceLock<fleetd_planner::RunningReader>,
    tasks: &fleetd_tasks::Tasks,
    owner_ask_re: Option<&regex_lite::Regex>,
) -> serde_json::Value {
    const OPEN: [&str; 6] = ["open", "active", "triage", "todo", "in_progress", "claimed"];
    const ROW_LIMIT: usize = 3;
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
    let cap = match held.inputs.limit(seat) {
        Ok(c) => match c.limit {
            fleetd_planner::capacity::Limit::Lanes(n) => Some(n as i64),
            fleetd_planner::capacity::Limit::Uncapped => None,
            fleetd_planner::capacity::Limit::Unknown => {
                return sample(None, None, Some(format!("its budget did not read ({})", c.source)));
            }
        },
        Err(raised) => {
            return sample(None, None, Some(format!("its budget did not read ({}: {})", raised.kind, raised.text)));
        }
    };
    let planner_settings = match held.inputs.settings.as_ref() {
        Ok(s) => s,
        Err(why) => {
            return sample(cap, None, Some(format!("its lanes did not read (settings unread: {why})")));
        }
    };
    let dir = planner_settings.path(root, "planner.slots_dir");
    let memo_s = planner_settings.number("stopguard.slots_memo_s").unwrap_or(300.0);
    let max = planner_settings.number("planner.slots_memo_max_bytes").unwrap_or(65536.0).max(1.0) as u64;
    let memo = fleetd_planner::pace::memo_path(&dir, seat);
    let running = match fleetd_tasks::lane_census::session_from_memo(&memo, seat, now, memo_s, max) {
        Err(why) => return sample(cap, None, Some(format!("its lanes did not read ({why})"))),
        Ok(Some(session))
            if session
                .get("transcript_path")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|p| !p.is_empty()) =>
        {
            let Some(read_running) = lane_running.get() else {
                return sample(cap, None, Some("its lanes did not read (duty 10's census is not bound yet)".into()));
            };
            match read_running(&session, now) {
                Ok(verdicts) if verdicts.values().any(Option::is_none) => {
                    return sample(cap, None, Some("its lanes did not read (a subagent transcript tail was unreadable)".into()));
                }
                Ok(verdicts) => verdicts.values().filter(|v| **v == Some(true)).count() as i64,
                Err(why) => return sample(cap, None, Some(format!("its lanes did not read ({why})"))),
            }
        }
        Ok(_) => {
            let census = fleetd_planner::pace::Census {
                dir,
                max_bytes: max,
                stopped: Default::default(),
            };
            match census.fresh(seat, now, &held.knobs).and_then(|m| m.running) {
                Some(n) => n,
                None => {
                    return sample(cap, None, Some("its lanes did not read (no fresh free-slots memo for this seat)".into()));
                }
            }
        }
    };
    let task_st = match fleetd_tasks::settings::Settings::load(root) {
        Ok(st) => st,
        Err(why) => return sample(cap, Some(running), Some(format!("the task fold did not read ({why})"))),
    };
    let view = match tasks.task_rows(&task_st) {
        Ok(v) => v,
        Err(why) => return sample(cap, Some(running), Some(format!("the task fold did not read ({why})"))),
    };
    let native = match tasks.rows() {
        Ok(rows) => rows,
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
    for val in native {
        let Some(map) = val.as_object() else { continue };
        let Some(tid) = map.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if view.contains_key(tid) || mine.contains_key(tid) {
            continue;
        }
        if map
            .get("owner")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|o| o.eq_ignore_ascii_case(seat))
        {
            mine.insert(tid.to_owned(), fleetd_tasks::union::task_row(map));
        }
    }
    let mut held_out: Vec<(String, String)> = Vec::new();
    let mut queued: Vec<(String, &fleetd_tasks::record::Row)> = Vec::new();
    for (tid, row) in &mine {
        let status_ok = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|st| OPEN.contains(&st));
        if !status_ok {
            continue;
        }
        let val = serde_json::Value::Object(row.clone());
        if let Some(why) = lanefill_held_out_why(&val, now, owner_ask_re) {
            held_out.push((tid.clone(), why));
        } else {
            queued.push((tid.clone(), row));
        }
    }
    queued.sort_by(|(aid, arow), (bid, brow)| {
        let ak = fleetd_tasks::record::rank_key(arow, &task_st.priorities, &task_st.rank);
        let bk = fleetd_tasks::record::rank_key(brow, &task_st.priorities, &task_st.rank);
        ak.cmp(&bk).then_with(|| aid.cmp(bid))
    });
    let rows: Vec<String> = queued.iter().take(ROW_LIMIT).map(|(tid, _)| tid.clone()).collect();
    let mut sorted_ids: Vec<&str> = queued.iter().map(|(tid, _)| tid.as_str()).collect();
    sorted_ids.sort_unstable();
    let queued_set = fleetd_infra::crypto::sha256_hex(sorted_ids.join("\n").as_bytes())[..16].to_owned();
    let why = (!held_out.is_empty()).then(|| {
        let named = held_out
            .iter()
            .take(ROW_LIMIT)
            .map(|(tid, w)| format!("{tid} ({w})"))
            .collect::<Vec<_>>()
            .join("; ");
        let more = if held_out.len() > ROW_LIMIT {
            format!("; +{} more", held_out.len() - ROW_LIMIT)
        } else {
            String::new()
        };
        format!(
            "{} owned row(s) wait on another party, each with its reason on the row: {named}{more}",
            held_out.len()
        )
    });
    let under = cap.is_some_and(|c| c > 0 && running < c);
    serde_json::json!({
        "seat": seat,
        "cap": cap,
        "running": running,
        "queued": !queued.is_empty(),
        "rows": rows,
        "queued_set": queued_set,
        "under": under,
        "why": why,
    })
}

fn lanefill_held_out_why(
    row: &serde_json::Value,
    now: f64,
    owner_ask_re: Option<&regex_lite::Regex>,
) -> Option<String> {
    static WAIT_RE: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let cut = |s: &str, max: usize| -> String { s.chars().take(max).collect() };
    if let Some(placed) = row.get("placed").and_then(serde_json::Value::as_object) {
        if placed.get("state").and_then(serde_json::Value::as_str) == Some("held") {
            let why = placed
                .get("why")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("no reason recorded");
            return Some(format!("the door holds it: {}", cut(why, 120)));
        }
    }
    if fleetd_bones::lane_passes::waits_on_own_clock(row, now) {
        let because = row
            .get("clock_move")
            .and_then(|m| m.get("because"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return Some(format!("its owner moved its clock: {}", cut(because, 120)));
    }
    if let Some((why, false)) = fleetd_tasks::actuator::row_blocker(row) {
        return Some(cut(&why, 120));
    }
    if let Some(because) = row
        .get("clock_move")
        .and_then(|m| m.get("because"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let rx = WAIT_RE.get_or_init(|| {
            regex_lite::Regex::new(
                r"(?i)\b(?:(?:waits?|waiting|held|holds?|holding|parked|pending)\s+(?:on|for|behind|until)|blocked\s+(?:on|by|behind))\s+(?:(?:a|an|the)\s+)?(?:reply\s+from\s+|answer\s+from\s+|word\s+from\s+)?[A-Za-z][A-Za-z0-9_'-]*",
            )
            .expect("static wait regex")
        });
        if let Some(m) = rx.find(because) {
            return Some(format!("its moved clock names an external wait: {}", cut(m.as_str().trim(), 120)));
        }
    }
    if let Some(rx) = owner_ask_re {
        let observed_ev = row
            .get("observed")
            .and_then(|o| o.get("evidence"))
            .and_then(serde_json::Value::as_str);
        for text in [
            row.get("note").and_then(serde_json::Value::as_str),
            row.get("next").and_then(serde_json::Value::as_str),
            observed_ev,
        ]
        .into_iter()
        .flatten()
        {
            if rx.is_match(text) {
                let line = text
                    .lines()
                    .find(|l| rx.is_match(l))
                    .unwrap_or(text)
                    .trim();
                return Some(format!("its own words ask the owner: {}", cut(line, 140)));
            }
        }
    }
    None
}

fn escalation_lead(global: &Path) -> Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    escalation_lead_at(fleet_home, fab_home)
}

fn escalation_lead_at(
    fleet_home: std::path::PathBuf,
    fab_home: std::path::PathBuf,
) -> Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync> {
    Arc::new(move || Ok(fleetd_gates::keeper::escalation::lead(&fleet_home, &fab_home, phase::own_release_root().as_deref())))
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

/// Duty 2's bodies on duty 5's clock (reserve-park, seat-affects, seat-memory, seat value, mood obligations), with the
/// seams they act through: the settings catalog, duty 9's delivery, duty 8's task union and duty 2's own relaunch door.
fn seat_bodies(bones: &fleetd_bones::Bones, seats: &Arc<fleetd_seats::SeatsDuty>, tasks: &Arc<fleetd_tasks::Tasks>, global: &Path, state_root: &Path, chat_dir: &Path) -> Result<(), String> {
    let catalog = fleetd_store::SettingsDuty::new(global);
    let setting: fleetd_seats::bodies::Setting = Arc::new(move |key: &str| {
        catalog.fold().get("fleet").and_then(|p| p.lookup(key, None))
            .map_or(serde_json::Value::Null, |(v, _)| fleetd_store::settings::val::to_serde(&v))
    });
    let (fold, root) = (Arc::clone(tasks), global.to_path_buf());
    let rows: fleetd_bones::bnw::Rows = Arc::new(move || fold.task_rows(&fleetd_tasks::settings::Settings::load(&root)?));
    let door = Arc::clone(seats);
    let relaunch: fleetd_seats::bodies::Relaunch = Arc::new(move |seat: &str, args: &[String]| door.relaunch_by_kernel(seat, args));
    let seams = fleetd_seats::bodies::Seams { setting, relaunch: Some(relaunch), tell: Some(landtell::bones(chat_dir, state_root)), rows: Some(rows) };
    // Duty 10's api-credit verdict for the seats a fallback_of= key names, read as the idle-seat headroom reads it.
    let planner_root = global.to_path_buf();
    let gates: fleetd_seats::reservepark::CreditGates =
        Arc::new(move |seats: &[String], now: f64| fleetd_planner::reading::fallback_gates(&planner_root, seats, now));
    fleetd_seats::bodies::mount(bones, Arc::clone(seats), seams, Some(gates))
}

struct CustodyOutboxBody {
    tasks: Arc<fleetd_tasks::Tasks>,
    every: std::time::Duration,
}

impl fleetd_bones::clock::Body for CustodyOutboxBody {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        ctx.wake_in(self.every);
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
                owner_push: NotifyPush)
                -> Result<(), String> {
    use fleetd_planner::{orcaread, usageread};
    let s = fleetd_planner::settings::Settings::load(global).unwrap_or_else(|_| fleetd_planner::settings::Settings::empty());
    let first = |key: &str, fallback: f64| Some(fleetd_infra::time::safe_duration_secs(s.number(key).unwrap_or(fallback).max(1.0)));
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
            due_in: first("orcaread.first_s", 60.0),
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
            due_in: first("usageread.first_s", 45.0),
            at_start: false,
            doc: usageread::PASS_DOC.to_owned(),
            body: Box::new(usageread::Pass::new(global, user_home.as_deref(), kept, Arc::new(usageread::run_bounded), tell)
                .with_seat_rows(seat_rows)
                .with_push(Arc::new(move |body, kind, source, title| owner_push(body, kind, source, title).0.rc == 0))),
        })
        .map_err(|e| format!("duty 10 usage: {e}"))
}

fn mount_custody_outbox(bones: &fleetd_bones::Bones, tasks: &Arc<fleetd_tasks::Tasks>) -> Result<(), String> {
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
                body: Box::new(CustodyOutboxBody { tasks: Arc::clone(tasks), every }),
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
            let pager = fleetd_seats::wallturn::Pager { lead: &lead, deliver: &deliver };
            let lines = self.0.wall_turns(now, Some(&pager), None);
            ctx.wake_in(std::time::Duration::from_secs_f64(WALL_TURNS_EVERY_S)); // duration-secs-f64-allow: compile-time constant WALL_TURNS_EVERY_S
            if lines.is_empty() { fleetd_bones::clock::Outcome::Unchanged } else { fleetd_bones::clock::Outcome::Changed }
        }
    }
    let m = fleetd_bones::clock::Mount {
        inputs: Vec::new(),
        due_in: Some(std::time::Duration::from_secs_f64(WALL_TURNS_EVERY_S)), // duration-secs-f64-allow: compile-time constant WALL_TURNS_EVERY_S
        at_start: false,
        doc: "a wall's end types its seat's turn: a stated vendor wall's reset, and the wall-park actuator's due wake and newly told walls (duty 2 wallturn, wallpark)".to_owned(),
        body: Box::new(WallTurns(Arc::clone(seats), landtell::bones(chat_dir, state_root), setting.clone())),
    };
    bones.mount("timer:kernel:tick:devin-rate-limit", m).map_err(|e| format!("duty 2 wall-turns: {e}"))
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
            let lanes = |_: &str| (Vec::new(), Some("no lane ledger is bound here".to_owned()));
            let tickets = fleetd_seats::walldoor::tickets_of(self.landfast.clone());
            let (seats, tell) = (Arc::clone(&self.seats), Arc::clone(&self.tell));
            let setting = self.setting.clone();
            let page = move |seat: &str, text: &str, key: &str| {
                let record = seats.records().ok().and_then(|mut records| records.remove(seat)).unwrap_or_default();
                if let Some(lead) = seats.lead_for(&record, &|k| setting.found(k)) {
                    let _ = tell(&lead, text, key);
                }
            };
            let seams = fleetd_seats::walldoor::Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &page, hands: None };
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
    let body = WallDoor {
        seats: Arc::clone(seats),
        door: fleetd_seats::walldoor::Door::new(global).with_rows(rows, landtell::bones_room(chat_dir, state_root)),
        global: global.to_path_buf(),
        landfast: fab_home.join("_global").join(".state").join("landfast"),
        tell: landtell::bones(chat_dir, state_root),
        setting: setting.clone(),
    };
    seats.bind_pane_door(body.door.clone(), body.landfast.clone())?;
    let m = fleetd_bones::clock::Mount {
        inputs: Vec::new(),
        due_in: Some(fleetd_infra::time::safe_duration_secs(seats.wall_door_look_s())),
        at_start: false,
        doc: "a seat at a wall its error dates is rested until it and resumed after it (duty 2 walldoor)".to_owned(),
        body: Box::new(body),
    };
    bones.mount("timer:kernel:tick:wall-door", m).map_err(|e| format!("duty 2 wall-door: {e}"))
}

fn arrived_from_lands(keeper: &fleetd_gates::watch::Held) -> fleetd_bones::conflict::Arrived {
    let lands = Arc::clone(keeper);
    std::sync::Arc::new(move || {
        let state = fleetd_bones::clock::hold(&lands);
        (state.lands.arrived.clone(), state.lands.arrived_ref.clone())
    })
}

fn conflict(bones: &fleetd_bones::Bones, global: &Path, keeper: &fleetd_gates::watch::Held) -> Result<(), String> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    let settings = bones.settings().clone();
    let manifest = phase::own_release_root().map(|r| r.join("artifact-manifest.json"));
    let release_tree = phase::own_release_root();
    let found = std::sync::Mutex::new(None::<fleetd_bones::conflict::Where>);
    let manifest_in = manifest.clone();
    let fleet_home_in = fleet_home.clone();
    let tree = release_tree
        .clone()
        .unwrap_or_else(|| global.to_path_buf());
    let resolve: fleetd_bones::conflict::Resolve = std::sync::Arc::new(move || {
        if let Some(w) = found.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(w);
        }
        let named = ["land.meter.repo", "keeper_lag.repo"]
            .iter()
            .filter_map(|k| settings.raw(k).and_then(serde_json::Value::as_str))
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let home_repo = manifest_in.as_ref().and_then(|m| {
            fleetd_infra::fs::read_regular(m).ok().and_then(|b| {
                fleetd_infra::json::decode::<serde_json::Value>(&b).ok()
            }).and_then(|d| d.get("home_repo")?.as_str().map(str::to_owned))
        });
        let candidate = named.or(home_repo).unwrap_or_else(|| {
            fleetd_gates::land::lander::project_root(&tree).to_string_lossy().into_owned()
        });
        let ran = fleetd_gates::land::git::run(
            Path::new(&candidate),
            &["rev-parse", "--show-toplevel"],
            std::time::Duration::from_secs(10),
            &[("GIT_CONFIG_GLOBAL", "/dev/null")],
        );
        let top_text = fleetd_gates::land::git::py_strip(&ran.out);
        if ran.code != 0 || top_text.is_empty() {
            return Err(format!("no git checkout at {candidate} (land.meter.repo, keeper_lag.repo)"));
        }
        let top = PathBuf::from(top_text);
        let latch = fleetd_gates::land::lander::state_dir_path(&fab_home, &fleet_home_in, &top).join("conflict-delivery");
        let trunk = fleetd_gates::land::lander::canonical_trunk_ref(&top, std::time::Duration::from_secs(10)).ok();
        let w = fleetd_bones::conflict::Where { latch, repo: top, trunk };
        *found.lock().unwrap_or_else(|e| e.into_inner()) = Some(w.clone());
        Ok(w)
    });
    let git: fleetd_bones::conflict::Git = std::sync::Arc::new(|dir, args, bound| {
        let ran = fleetd_gates::land::git::run(dir, args, bound, &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
        (ran.code, ran.out)
    });
    let arrived = arrived_from_lands(keeper);
    let unbound_dir = global.join(bones.settings().conflict_unbound_dir.as_str());
    let mut unbound = vec![
        fleetd_bones::clock::Input::File(global.join("settings.json")),
        fleetd_bones::clock::Input::Dir(unbound_dir),
        fleetd_bones::clock::Input::File(fleet_home.join("_global").join("registry.json")),
    ];
    if let Some(m) = &manifest {
        unbound.push(fleetd_bones::clock::Input::File(m.clone()));
    }
    fleetd_bones::conflict::mount(
        bones,
        resolve,
        git,
        arrived,
        bones.settings().deferred_retry,
        bones.settings().conflict_unanswered,
        unbound,
    )
    .map_err(|e| format!("duty 9 conflict: {e}"))
}

fn flips(
    bones: &fleetd_bones::Bones,
    global: &Path,
    keeper: &fleetd_gates::watch::Held,
    resume: Option<fleetd_bones::flips::Resume>,
) -> Result<fleetd_bones::flips::Flips, String> {
    let k = std::sync::Arc::clone(keeper);
    let flip: fleetd_bones::flips::FlipNow = std::sync::Arc::new(move || {
        let state = fleetd_bones::clock::hold(&k);
        state.lands.flip.as_ref().map(|f| fleetd_bones::health_passes::flips::FlipRecord {
            commit: f.commit.clone(),
            at: f.at,
            last: f.last,
            action: f.action.clone().unwrap_or_default(),
        })
    });
    let k2 = std::sync::Arc::clone(keeper);
    let (g, actions) = (global.to_path_buf(), bones.settings().release_flip_actions.clone());
    let unread: fleetd_bones::flips::Unread = std::sync::Arc::new(move || {
        let last = fleetd_bones::clock::hold(&k2).lands.flip.as_ref().map(|f| f.last);
        fleetd_bones::flips::journal_unread(&g, &actions, last)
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
    let timeout = fleetd_infra::time::safe_duration_secs(bones.settings().num("bones.read_timeout_s").max(1.0));
    let show: fleetd_bones::rollout::Show = std::sync::Arc::new(move |sha: &str| {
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

fn keeper_watch(
    bones: &fleetd_bones::Bones,
    global: &Path,
    chat_dir: &Path,
    state_root: &Path,
    land: &Arc<fleetd_gates::land::LandDuty>,
) -> Result<fleetd_gates::watch::Held, String> {
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    let pushed = global.to_path_buf();
    let metered = Arc::clone(land);
    let proof_jobs = landfab::proof_jobs(&fab_home, global);
    let binds = fleetd_gates::watch::Binds {
        tell: landtell::bones(chat_dir, state_root),
        push: Arc::new(move |text: &str| fleetd_actuators::notify_cli::owner_push(&pushed, text, "trunk keeper lag", "storm", "keeper-lag", None)),
        wake: Arc::new(fleetd_gates::watch::systemctl_wake),
        fetch: Arc::new(fleetd_gates::watch::git_fetch),
        meter: Some(Arc::new(move |repo: &Path, at: f64, jobs: Option<&[fleetd_gates::watch::lands::ProofJob]>| metered.meter_pass(repo, at, jobs))),
        proof_jobs: Some(proof_jobs),
        fleet_home,
        fab_home,
        release_root: phase::own_release_root(),
    };
    let room = landtell::room_post(chat_dir, state_root);
    let held = fleetd_gates::watch::mount_with_room(bones, binds.clone(), room).map_err(|e| format!("duty 4 keeper watch: {e}"))?;
    // Duty 5's self-healing reads the keeper's logs, the land ledger and the running code from this checkout.
    bones.bind_measured(fleetd_gates::watch::measured(&held, &binds));
    Ok(held)
}

fn pushes(bones: &fleetd_bones::Bones, global: &Path) -> Result<(), String> {
    let num = |key: &str, default: f64| {
        bones
            .settings()
            .raw(key)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(default)
    };
    let window_h = num("notify.review_window_h", 168.0);
    let within_h = num("notify.acted_within_h", 24.0);
    let owner_pushes = global.join(".state").join("owner-pushes.jsonl");
    let owner_decisions = global.join("owner-decisions.jsonl");
    fleetd_bones::land_passes::mount_pushes(bones, &owner_pushes, &owner_decisions, window_h, within_h)
        .map_err(|e| format!("duty 5 pushes: {e}"))?;
    fleetd_bones::tails::mount_owner(bones, &owner_pushes, &owner_decisions, window_h)
        .map_err(|e| format!("duty 9 owner tails: {e}"))
}

fn fire_inbox_state(fire_home: &Path) -> fleetd_actuators::resident::InboxState {
    let inbox = fire_home.join("inbox");
    Arc::new(move |seat: &str| fleetd_seats::record::seat_dir(&inbox, seat).map_err(|e| e.to_string()))
}

/// Duty 14's resident bodies on duty 5's clock.
fn resident(bones: &Arc<fleetd_bones::Bones>, global: &Path, state_root: &Path, chat_dir: &Path, setting: &residentpasses::Setting) -> Result<(), String> {
    use fleetd_actuators::resident as d14;
    let live = setting.clone();
    let setting: d14::Setting = Arc::new(move |key: &str| live.value(key));
    let chat = chat_dir.to_path_buf();
    let rooms: d14::Rooms = {
        let chat = chat.clone();
        Arc::new(move || {
            let mut names = Vec::new();
            for dir in [chat.clone(), chat.join("dm")] {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.extension().is_some_and(|x| x == "jsonl") {
                            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                names.push(stem.to_string());
                            }
                        }
                    }
                }
            }
            names.sort();
            names.dedup();
            names
        })
    };
    let path_of: d14::PathOf = {
        let chat = chat.clone();
        Arc::new(move |room: &str| {
            for dir in [chat.clone(), chat.join("dm")] {
                let p = dir.join(format!("{room}.jsonl"));
                if p.is_file() {
                    return Ok(p);
                }
            }
            Err(format!("no chat room file named {room}"))
        })
    };
    let inbox_state = fire_inbox_state(&global.join("fire"));
    d14::mount(
        bones,
        &d14::Resident {
            setting,
            tell: landtell::bones(chat_dir, state_root),
            chat_dir: chat,
            rooms,
            path_of,
            inbox_state,
            experts_dir: global.to_path_buf(),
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

pub fn run() -> i32 {
    run_estate(None)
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
            let chat_dir = root.join(&settings.chat_dir);
            let gated = std::env::var_os(listen::ACCEPT_GATE_ENV).is_some_and(|v| !v.is_empty());
            // A first start has no installer to make the root. Create only missing directories, never through a link.
            // A handover must find the existing estate, and every start still checks ownership and privacy before use.
            if !gated && std::fs::symlink_metadata(&root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                fleetd_seats::home::create_private_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
            }
            listen::check_private(&root)?;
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
                let until = handover::fallback_store_wait().map(|wait| std::time::Instant::now() + wait);
                let store = server::take_identity_store(&root, settings.stop_poll, until, None)
                    .map_err(|e| not_started(&root, install_kind(&global), e))?;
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
            startlog::welcome(settings::unread(&global));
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
                            .map_or_else(|_| settings::Settings::defaults().stop_budget, |s| s.stop_budget);
                        fallback.run_previous(&e, handover::store_wait(budget))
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
        // The exit tail, bounded by handover::EXIT_TAIL so the next front's store wait (handover::store_wait) always
        // outlasts this process: what is left past it ends with the exit, which lets the store go too.
        let (tail_done, tail) = std::sync::mpsc::channel();
        let (tail_front, tail_store) = (Arc::clone(front), Arc::clone(store));
        let spawned = std::thread::Builder::new().name("fleetd-exit-tail".into()).spawn(move || {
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
    // A stop of a start past its ready stage stops its front as a served one (it said READY=1, so the service manager
    // expects STOPPING=1): take_front waited for it.
    let Some((front, store)) = served else {
        // Stopped mid-start: nothing serves yet, so there is nothing to drain. What a duty started is ended, and the
        // process exits with the start unfinished (its socket and phase records are a stale front's, which the next start
        // takes over as after any crash).
        startlog::stage("stopped before the start finished");
        let ended = fleetd_infra::proc::end_children();
        eprintln!("fleetd: stop: a stop signal during the start; ended children {ended:?}; exiting");
        return 0;
    };
    let budget = front.settings.stop_budget;
    if front.stop_within(budget) {
        store.close();
    } else {
        // The signal is heard on this thread's sigwait, never on a work thread, so a wedged duty cannot hold it; what a
        // duty started is ended here, since a child started during the stop never got the service manager's SIGTERM.
        let ended = fleetd_infra::proc::end_children();
        eprintln!(
            "fleetd: stop: past fleetd.stop_budget_s ({} s) with the duties' stop unfinished; ended children {ended:?}; exiting",
            budget.as_secs_f64()
        );
    }
    0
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
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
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

/// PIDs a handed-over front must spare when ending ephemeral children: the successor front `next` plus every live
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
    /// PLAN.md's duty table as the budgets check reads it: each duty's crate.
    const BUDGETS: &str = include_str!("../../../../checks/budgets.json");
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
    struct Budgets {
        duties: Vec<Budget>,
    }

    #[derive(Deserialize)]
    struct Budget {
        duty: u8,
        #[serde(rename = "crate")]
        krate: String,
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
        let budgets: Budgets =
            fleetd_infra::json::decode(BUDGETS.as_bytes()).map_err(|e| format!("budgets: {e}"))?;
        let crates: BTreeMap<u8, String> = budgets.duties.into_iter().map(|b| (b.duty, b.krate)).collect();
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
            if crates.get(&row.duty) != Some(&row.krate) {
                return Err(format!("{at}: {} is not the crate checks/budgets.json gives the duty", row.krate));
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

    /// `routes unbuilt` proves the kept client has a handler, not that serveCLI's words reach a duty.
    /// Resolve, never execute, the advertised calls: even a usage or refusal is an answer, but an
    /// unclaimed ledger row (fleet toggle) becomes a transport-shaped route_no_answer in the client.
    #[test]
    fn every_shipped_piece_route_has_an_answer() {
        use crate::duty::{register, FrontDuty};
        use serde_json::{json, Value};
        use std::{path::Path, process::Command, sync::Arc};

        let root = scratch("piece-routes");
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        // Ask the overlaid binary once. In particular, fab release goes to cli.run but fab run does not.
        let client = std::env::var_os("FLEETC_KEPT_BIN").filter(|p| !p.is_empty()).map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let bin = root.join("fleetc");
                let built = Command::new("sh").arg(repo.join("scripts/build-kept-fleet"))
                    .arg(repo.join("go/client")).arg(&bin).output().unwrap();
                assert!(built.status.success(), "{built:?}");
                bin
            });
        let out = Command::new(client).args(["routes", "handlers"]).env_clear().env("HOME", &root).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let handlers: BTreeMap<String, BTreeSet<String>> = serde_json::from_slice(&out.stdout).unwrap();
        let table: Value = serde_json::from_str(include_str!("../../../../go/kept-client/routes-client.json")).unwrap();
        let pieces: Value = serde_json::from_str(include_str!("../../fleetd-release/src/shipped_pieces.json")).unwrap();
        let routes: Vec<_> = pieces["pieces"].as_object().unwrap().values().filter_map(|p| p.get("routes"))
            .flat_map(|rows| rows.as_array().unwrap()).map(|r| r.as_str().unwrap()).collect();
        assert!(routes.contains(&"fleet toggle"), "missing regression witness");

        // As in server::start_with_opening, the front's own duty joins the composition before registration.
        let chat = root.join("chat");
        let mut duties = crate::duties_at(&root, &root, &chat).unwrap();
        duties.push(Arc::new(FrontDuty::new(Arc::default(), Arc::new(crate::heap::HeapCensus::new()),
                                            &root, &root, None, &chat)));
        let registry = register(&crate::routes::Table::ledger(), duties).unwrap();
        let mut missing = Vec::new();
        for name in routes {
            // The table's one-hop aliases and bare defaults (chat read, codex list) precede dispatch.
            let target = match table["aliases"][name].as_array() {
                Some(words) => words.iter().map(|w| w.as_str().unwrap()).collect::<Vec<_>>().join(" "),
                None => table["domains"].as_object().unwrap().values().find(|d| d["prefix"] == name)
                    .and_then(|d| d["bare"].as_str()).unwrap_or(name).to_owned(),
            };
            if table["retired"][&target].is_object() || table["not_yet"][&target].is_object() {
                continue; // explicit client refusal
            }
            // A piece may name a subcommand of a routed verb (fleet friction cost).
            let Some(verb) = std::iter::successors(Some(target.as_str()), |s| s.rsplit_once(' ').map(|p| p.0))
                .find(|v| table["routes"][*v] == "new") else {
                missing.push(format!("{name}: no client route"));
                continue;
            };
            if !handlers["front"].contains(verb) {
                if !handlers["fab"].contains(verb) && !handlers["native"].contains(verb) {
                    missing.push(format!("{name}: no compiled handler for {verb}"));
                }
                continue;
            }
            // Front handlers that answer locally or send a dedicated op rather than cli.run.
            let op = match verb {
                "fleet help" | "fleet door" | "fleet corpus backup" | "fab ci trunk" | "fab test split"
                | "fab train" | "fab work" => continue,
                "fleet identity grant" => "identity.grant",
                "fleet identity reconcile" => "identity.reconcile",
                "fleet unit enrol" => "identity.add",
                "fleet settings" => "settings.cli_read",
                "fleet chat read" => "chat.read",
                "fleet dm" => "chat.post",
                "fleet pause" => "pause.cmd",
                "lab eval" => "eval.cmd",
                "fleet decide" | "fleet asks" | "fleet away" | "fleet back" | "fleet whoami" | "fleet step"
                | "fab goal" | "fab dispatch" | "fab owed" | "fab review" | "fab preread" | "fab projections" => "owner.run",
                v if v.starts_with("fleet store ") && v != "fleet store backup" => "store.command",
                _ => fleetd_infra::duty::WORDS_OP,
            };
            if op != fleetd_infra::duty::WORDS_OP {
                if !registry.ops.contains_key(op) {
                    missing.push(format!("{name}: no handler for {op}"));
                }
                continue;
            }
            // The client strips the product; the longest matching verb must have an owner.
            // A local usage answer alone must not cover a missing resident route.
            let words: Vec<_> = target.split_whitespace().skip(1).collect();
            let request = json!({"words": words});
            match registry.route_words(request.as_object().unwrap()) {
                Ok(served) if std::ptr::eq(served, &registry.front) => missing.push(format!("{name}: unknown words {words:?}")),
                Ok(_) => {}
                Err(e) => missing.push(format!("{name}: {:?}", e.refusal)),
            }
        }
        registry.stop();
        let _ = std::fs::remove_dir_all(root);
        assert!(missing.is_empty(), "shipped routes with no answer:\n{}", missing.join("\n"));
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
        let budgets: Budgets = fleetd_infra::json::decode(BUDGETS.as_bytes()).unwrap();
        let settings: CheckSettings = fleetd_infra::json::decode(CHECK_SETTINGS.as_bytes()).unwrap();
        for root_crate in &settings.binary_roots {
            if let Some(b) = budgets.duties.iter().find(|b| &b.krate == root_crate) {
                composed.insert(b.duty);
            }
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

    /// The fire inbox join takes the one seat-name rule: `..` (the fire home itself) and a `/` are refused, never joined;
    /// real names, a leading dot or dash among them, join under `<fire>/inbox`.
    #[test]
    fn the_fire_inbox_join_refuses_a_word_that_is_no_seat_name() {
        let fire = std::path::Path::new("/nonexistent/fire");
        let state = super::fire_inbox_state(fire);
        for bad in ["..", ".", "a/b", "../x", ""] {
            assert!(state(bad).is_err(), "{bad:?} joined: {:?}", state(bad));
        }
        for ok in ["a.b", ".hidden-ok", "-x"] {
            assert_eq!(state(ok), Ok(fire.join("inbox").join(ok)));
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

    /// `fleet q cost-plan` registers on the real composition: duty 10 answers it and the front's own `register` accepts it against the CLI ledger (a verb missing from the ledger, or given to another duty, makes `register` refuse and the front never starts).
    #[test]
    fn q_cost_plan_registers_on_the_composed_front_as_duty_10s() {
        let root = std::env::temp_dir().join(format!("g5costplan{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let duties = super::duties(&root).unwrap();
        let planner = duties.iter().find(|d| d.number() == 10).expect("duty 10 is composed");
        assert!(planner.verbs().contains(&"q cost-plan"), "duty 10 answers q cost-plan: {:?}", planner.verbs());
        let registry = crate::duty::register(&Table::ledger(), vec![std::sync::Arc::clone(planner)]);
        assert!(registry.is_ok(), "the front refuses to start: {:?}", registry.err());
        for duty in &duties {
            duty.stop();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The kernel's escalation seat lookup reads duty 4's one lookup (`keeper::escalation::lead`).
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

    #[test]
    fn wall_door_tick_and_compose_do_not_reparse_shipped_settings_catalog() {
        let wall_root = std::env::temp_dir().join(format!("g5walldoor-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wall_root);
        std::fs::DirBuilder::new().mode(0o700).create(&wall_root).unwrap();
        let chat = wall_root.join("chat");
        let bones = fleetd_bones::Bones::start(&wall_root).unwrap();
        let seats = std::sync::Arc::new(super::seats_duty(&wall_root, &wall_root, &chat));
        let shared_duty = std::sync::Arc::new(fleetd_store::SettingsDuty::new(&wall_root));
        let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::clone(&shared_duty));
        assert_eq!(
            setting.found("eval.runs_dir"),
            Some(serde_json::Value::String("fleet/evals/runs".to_owned()))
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
        let _ = std::fs::remove_dir_all(&wall_root);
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
        let ledger = root.join("land_runs.jsonl");
        std::fs::write(&ledger, "").unwrap();
        let mut settings = serde_json::json!({"fire.cure_red": true, "release.follow.land_runs": ledger});
        let write = |doc: &serde_json::Value| std::fs::write(global.join("settings.json"), doc.to_string()).unwrap();
        write(&settings);
        let bones = std::sync::Arc::new(fleetd_bones::Bones::start(&global).unwrap());
        let duty = std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = crate::residentpasses::Setting::from_duty(duty);
        super::resident(&bones, &global, &state_root, &chat_dir, &setting).unwrap();

        // The checkout holds no such tip, so a cure that reads the new settings ends in that no, asking no model.
        settings["fire.repo"] = serde_json::json!(root);
        settings["console.voice_front_url"] = serde_json::json!("http://127.0.0.1:9");
        write(&settings);
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let row = serde_json::json!({"ts": ts, "lane": "lane/live", "tip": "abc123456789", "outcome": "red", "detail": "red"});
        std::fs::write(&ledger, format!("{row}\n")).unwrap();

        let home = fleetd_actuators::fire::FireHome::open(global.join("fire")).unwrap();
        let id = fleetd_actuators::resident::land_red_trajectory_id("lane/live", "abc123456789");
        // The cure's own end is the event waited on; the runner's timeout bounds a cure that never comes.
        let end = loop {
            let events = home.log_ledger(&id).verify_and_read().unwrap_or_default();
            if let Some(end) = events.into_iter().find(|e| e.kind == "cure_no" || e.kind == "cure_unready") {
                break end;
            }
            std::thread::yield_now();
        };
        bones.stop();
        let why = end.payload["why"].as_str().unwrap_or_default();
        assert!(end.kind == "cure_no" && why.contains("the tip abc123456789 is not in"), "{}: {why}", end.kind);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autoqueue_tick_reads_fab_settings_not_fleet_settings() {
        let root = std::env::temp_dir().join(format!("g5-autoqueue-fab-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = global.join("chat");
        let fab_home = root.join("fab");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        // Settings written to the fab product (where shipped_fab.json defines them), NOT fleet global/settings.json.
        std::fs::write(
            fab_home.join("_global/settings.json"),
            serde_json::json!({
                "land.autoqueue_seats": ["seat-q"],
                "land.autoqueue_look_s": 45
            })
            .to_string(),
        )
        .unwrap();
        let bones = std::sync::Arc::new(fleetd_bones::Bones::start(&global).unwrap());
        let tasks = std::sync::Arc::new(fleetd_tasks::Tasks::open_with_preread(&global, None));
        let seats = std::sync::Arc::new(super::seats_duty(&global, &state_root, &chat_dir));
        let chat = fleetd_chat::ChatDuty::new(&chat_dir, &state_root);
        let shared_duty = std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&global, Some(&fab_home)));
        let setting = crate::residentpasses::Setting::from_duty(shared_duty);
        let notifier: std::sync::Arc<dyn fleetd_tasks::owner::OwnerNotifier> =
            std::sync::Arc::new(super::FrontOwnerNotifier { global: global.clone() });
        let lane_running = std::sync::Arc::default();
        let lanefill_planner = std::sync::Arc::default();
        let planner_cell = std::sync::Arc::default();
        let lane_census = super::light_lane_census(&global, std::sync::Arc::clone(&seats), std::sync::Arc::clone(&lane_running));
        super::duty8_resident(
            &bones,
            &tasks,
            crate::readiness::Sample::default(),
            notifier,
            &seats,
            &global,
            &state_root,
            &chat,
            &setting,
            lane_census,
            lane_running,
            lanefill_planner,
            planner_cell,
            None,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while bones.job(fleetd_tasks::resident::autoqueue::TICK).is_none_or(|j| j.runs < 1)
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        // The pass runs on its own worker (never on the clock), so a listed seat's look is booked by a later run: ask
        // again until a run answers other than Unchanged. Empty seats start no worker and stay Unchanged.
        while bones
            .job(fleetd_tasks::resident::autoqueue::TICK)
            .is_some_and(|j| matches!(j.last.as_ref().map(|r| &r.outcome), Some(fleetd_bones::clock::Outcome::Unchanged)))
            && std::time::Instant::now() < deadline
        {
            let runs = bones.job(fleetd_tasks::resident::autoqueue::TICK).map_or(0, |j| j.runs);
            let _ = bones.ask(fleetd_tasks::resident::autoqueue::TICK);
            while bones.job(fleetd_tasks::resident::autoqueue::TICK).is_some_and(|j| j.runs <= runs) && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
        let job = bones.job(fleetd_tasks::resident::autoqueue::TICK).expect("auto-queue job mounted");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            job.period,
            Some(std::time::Duration::from_secs(45)),
            "auto-queue must read land.autoqueue_look_s from fab settings, not fleet settings: {job:?}"
        );
        let outcome = job.last.as_ref().map(|r| &r.outcome);
        assert!(
            !matches!(outcome, Some(fleetd_bones::clock::Outcome::Unchanged)),
            "auto-queue must read land.autoqueue_seats from fab settings instead of staying Unchanged on empty fleet settings: {job:?}"
        );
    }

    #[test]
    fn resolve_autoqueue_door_reads_fab_setting_honors_empty_off_and_rejects_unsafe_paths() {
        let root = std::env::temp_dir().join(format!("g5-autoqueue-door-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let fab_home = root.join("fab");
        let repo = root.join("repo");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::write(repo.join("scripts/land"), "#!/bin/sh\n").unwrap();
        std::fs::write(repo.join("scripts/custom-land"), "#!/bin/sh\n").unwrap();

        let setting_for = |doc: serde_json::Value| {
            std::fs::write(fab_home.join("_global/settings.json"), doc.to_string()).unwrap();
            crate::residentpasses::Setting::from_duty(std::sync::Arc::new(
                fleetd_store::SettingsDuty::with_homes(&global, Some(&fab_home)),
            ))
        };

        // Default when fab settings has no override: scripts/land.
        let s_default = setting_for(serde_json::json!({}));
        assert_eq!(super::resolve_autoqueue_door(&repo, &s_default).unwrap(), repo.join("scripts/land"));

        // Explicit empty string in fab settings switches the door OFF.
        let s_off = setting_for(serde_json::json!({"land.queue_door": ""}));
        let off_err = super::resolve_autoqueue_door(&repo, &s_off).unwrap_err();
        assert!(off_err.contains("explicitly empty"), "explicit empty land.queue_door must turn door off: {off_err}");

        // Custom checkout-relative path in fab settings is honored.
        let s_custom = setting_for(serde_json::json!({"land.queue_door": "scripts/custom-land"}));
        assert_eq!(super::resolve_autoqueue_door(&repo, &s_custom).unwrap(), repo.join("scripts/custom-land"));

        // Traversal and absolute paths are rejected.
        let s_dotdot = setting_for(serde_json::json!({"land.queue_door": "../escape"}));
        assert!(super::resolve_autoqueue_door(&repo, &s_dotdot).is_err());
        let s_abs = setting_for(serde_json::json!({"land.queue_door": "/bin/sh"}));
        assert!(super::resolve_autoqueue_door(&repo, &s_abs).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_autoqueue_door_rejects_symlinked_parent_dir_escape() {
        let root = std::env::temp_dir().join(format!("g5-autoqueue-door-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let fab_home = root.join("fab");
        let repo = root.join("repo");
        let outside = root.join("outside");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("land"), "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("escape")).unwrap();

        std::fs::write(
            fab_home.join("_global/settings.json"),
            serde_json::json!({"land.queue_door": "escape/land"}).to_string(),
        )
        .unwrap();
        let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::new(
            fleetd_store::SettingsDuty::with_homes(&global, Some(&fab_home)),
        ));
        let got = super::resolve_autoqueue_door(&repo, &setting);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            got.is_err(),
            "symlinked intermediate directory escaping the measured checkout must be refused: {got:?}"
        );
    }

    /// The bound tick over a real estate: a Grok seat whose page rounds its weekly wait to two days, and the pane host's
    /// usage record naming that pool's reset hours earlier.
    #[test]
    fn the_wall_door_rests_a_seat_until_its_own_pools_metered_reset() {
        let root = std::env::temp_dir().join(format!("g5walldoor-meter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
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
        let _ = std::fs::remove_dir_all(&root);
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
    use fleetd_bones::kernel::State;
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn now_ts() -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
    }

    fn append_latch(latch: &Path, line: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(latch).unwrap();
        writeln!(f, "{line}").unwrap();
        f.sync_all().unwrap();
    }

    #[test]
    fn the_conflict_arrived_seam_reads_duty4s_lands_fold() {
        let keeper: fleetd_gates::watch::Held = Default::default();
        let tip = "a".repeat(40);
        let trunk_ref = "refs/heads/main".to_owned();
        let at = 1_765_000_000.25;
        fleetd_bones::land_passes::lands_apply(
            &mut fleetd_bones::clock::hold(&keeper).lands,
            fleetd_bones::land_passes::LandEvent::Pushed {
                key: "land:test".to_owned(),
                at,
                observed_at: Some(at),
                old: Some("b".repeat(40)),
                new: tip.clone(),
                kind: "push".to_owned(),
                ref_name: Some(trunk_ref.clone()),
                forward: Some(true),
                lane: Some("lane/test".to_owned()),
                commits: Vec::new(),
            },
        );
        let arrived = super::arrived_from_lands(&keeper);
        let (tips, ref_name) = arrived();
        assert_eq!(tips.get(&tip), Some(&at));
        assert_eq!(ref_name.as_deref(), Some(trunk_ref.as_str()));
    }

    #[test]
    fn a_live_window_trunk_arrival_settles_an_unanswered_conflict() {
        let root = std::env::temp_dir().join(format!("g5frontconf{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("watched")).unwrap();
        std::fs::create_dir_all(root.join("repo")).unwrap();
        let bones = fleetd_bones::Bones::start(&root).unwrap();
        let latch = root.join("watched/conflict-delivery");
        let where_ = fleetd_bones::conflict::Where {
            latch: latch.clone(),
            repo: root.join("repo"),
            trunk: Some("refs/heads/main".into()),
        };
        let resolve: fleetd_bones::conflict::Resolve = std::sync::Arc::new(move || Ok(where_.clone()));
        let git: fleetd_bones::conflict::Git = std::sync::Arc::new(|_, _, _| (1, String::new()));
        let keeper: fleetd_gates::watch::Held = Default::default();
        fleetd_bones::conflict::mount(
            &bones,
            resolve,
            git,
            super::arrived_from_lands(&keeper),
            Duration::from_millis(200),
            Duration::from_secs(3600),
            Vec::new(),
        )
        .unwrap();
        let tip = "c".repeat(40);
        let at = now_ts();
        append_latch(
            &latch,
            &serde_json::json!({
                "identity": "lane/x", "tip": tip, "trunk": "refs/heads/main",
                "recipient": "seat-a", "files": ["src/a.rs"], "ts": at,
            })
            .to_string(),
        );
        let id = format!("resolve-conflict/{}@seat-a", &tip[..12]);
        let opened = Instant::now();
        loop {
            if bones.held(&id).is_some() {
                break;
            }
            assert!(opened.elapsed() < Duration::from_secs(15), "{id} never opened");
            std::thread::sleep(Duration::from_millis(10));
        }
        fleetd_bones::land_passes::lands_apply(
            &mut fleetd_bones::clock::hold(&keeper).lands,
            fleetd_bones::land_passes::LandEvent::Pushed {
                key: "land:test".to_owned(),
                at: at + 1.0,
                observed_at: Some(at + 1.0),
                old: Some("d".repeat(40)),
                new: tip.clone(),
                kind: "push".to_owned(),
                ref_name: Some("refs/heads/main".to_owned()),
                forward: Some(true),
                lane: Some("lane/x".to_owned()),
                commits: Vec::new(),
            },
        );
        bones.post("land.pushed", "", serde_json::Value::Null).unwrap();
        let began = Instant::now();
        let held = loop {
            if let Some(h) = bones.held(&id) {
                if h.state == State::Discharged {
                    break h;
                }
            }
            assert!(began.elapsed() < Duration::from_secs(15), "{id} never discharged: {:?}", bones.held(&id));
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            held.result.as_deref().is_some_and(|s| s.contains("reached trunk")),
            "{held:?}"
        );
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stack_layer_sources_binds_keeper_main_and_default_off_census() {
        let root = std::env::temp_dir().join(format!(
            "fleet-front-stack-sources-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let fab_home = root.join(".fab");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();

        let settings_duty = std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&global, Some(&fab_home)));
        let fleet_setting = super::residentpasses::Setting::from_duty(std::sync::Arc::clone(&settings_duty));
        let keeper: fleetd_gates::watch::Held = Default::default();
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        let seats = std::sync::Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None));
        let planner = std::sync::Arc::new(fleetd_planner::Planner::new(&global));
        let tasks = std::sync::Arc::new(fleetd_tasks::Tasks::open(&global));
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let census_reads = std::sync::Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(
            std::sync::Arc::clone(&seats),
            &global,
            &state_root,
            std::path::Path::new("/proc"),
        ));
        let chat = std::sync::Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global));
        let sources = super::stack_layer_sources(
            &global,
            &state_root,
            &fleet_setting,
            &keeper,
            &fab_home,
            &seats,
            &planner,
            &tasks,
            &chat,
            &census_reads,
            Default::default(),
        );
        let ls = fleetd_bones::stack_pass::layers::LayerSettings::defaults();
        let now = 1_797_163_200.0;

        // seat_releases source is bound and fails closed when not running from an installed release.
        let seat_rel_reader = sources.seat_releases.as_ref().expect("seat_releases source bound");
        assert!(seat_rel_reader(&ls, now).is_err());

        assert!(sources.settings_owed.is_some(), "the settings debt source must be bound independently of the port census");

        // Empty keeper fold fails closed (Err -> UNMEASURED), never ok.
        let main_reader = sources.main.as_ref().expect("main source bound");
        assert!(main_reader(&ls, now).is_err());

        // Populating the shared keeper fold with a fresh green verdict reads MainStatus::Green.
        fleetd_bones::land_passes::main_apply(
            &mut fleetd_bones::clock::hold(&keeper).main,
            now,
            86_400.0,
            fleetd_bones::land_passes::JudgedRow {
                at: now - 120.0,
                published_at: Some(now - 120.0),
                tip: Some("a".repeat(40)),
                main_tip: Some("a".repeat(40)),
                colour: "GREEN".into(),
                provenance: Some("whole".into()),
                modules: Some(10),
                red: 0,
                unread: 0,
                stale: false,
                gap: false,
                why: None,
                run_since: None,
                run_tip: None,
                reds: Vec::new(),
                charge: Some((0, 0)),
            },
        );
        let mv = main_reader(&ls, now).expect("fresh verdict reads");
        assert_eq!(mv.status, fleetd_bones::stack_pass::layers::MainStatus::Green);

        // default_off source reads real shipped catalogs and respects live settings overrides.
        let off_reader = sources.default_off.as_ref().expect("default_off source bound");
        let before = off_reader(&ls, now).expect("default_off census reads");
        assert!(before.switches >= 150, "expected shipped switches: {before:?}");
        assert!(before.overdue.iter().any(|o| o.key == "trash.reap_apply"));
        std::fs::write(global.join("settings.json"), r#"{"trash.reap_apply": true}"#).unwrap();
        let after = off_reader(&ls, now).expect("default_off census re-reads");
        assert!(!after.overdue.iter().any(|o| o.key == "trash.reap_apply"));
        // The meter must see the same live override, even without an installed release or planner sample.
        let enabled = |c: &fleetd_bones::stack_pass::layers::DefaultOffCensus| {
            let reading = c.readiness.as_ref().expect("readiness bound to the census");
            assert_eq!(reading.promise_fallbacks, None);
            reading.live.contains("fleet trash.reap_apply")
        };
        assert!(!enabled(&before));
        assert!(enabled(&after));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seat_releases_source_reads_live_seats_and_fails_closed() {
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;

        let live_sha = "a".repeat(40);
        let old_sha = "b".repeat(40);
        let root = std::env::temp_dir().join(format!(
            "fleet-front-seat-releases-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        // The estate's live link names live_sha: a seat with no pin runs its live client.
        let estate = global.join("artifacts/fleet/runtime");
        std::fs::create_dir_all(estate.join("releases").join(&live_sha)).unwrap();
        std::os::unix::fs::symlink(format!("releases/{live_sha}"), estate.join("live")).unwrap();

        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let put = |seat: &str, extra: serde_json::Value| {
            let mut rec = json!({"v": 2, "seat": seat, "harness": "claude-native"})
                .as_object()
                .cloned()
                .unwrap();
            if let Some(m) = extra.as_object() {
                for (k, v) in m {
                    rec.insert(k.clone(), v.clone());
                }
            }
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        };
        put("seat-ok-1", json!({"release_commit": live_sha}));
        put("seat-ok-2", json!({"release_commit": live_sha}));
        put("seat-old", json!({"release_commit": old_sha}));
        put("seat-missing", json!({}));
        put("seat-retired", json!({"release_commit": old_sha, "retired": true}));
        put("seat-archived", json!({"release_commit": old_sha, "archived": true}));
        put("seat-offline", json!({"release_commit": old_sha}));

        let make_census = |live_seats: &[&str], complete: bool| -> Census {
            let mut census = Census::default();
            if complete {
                census.sources.insert(Source::ProcListing, SourceState::Read);
                census.sources.insert(Source::Environ, SourceState::Read);
            } else {
                census.sources.insert(Source::ProcListing, SourceState::Read);
                census
                    .sources
                    .insert(Source::Environ, SourceState::Unreadable("eperm".into()));
            }
            for (idx, seat) in live_seats.iter().enumerate() {
                let pid = 1000 + idx as i32;
                census.rows.push(Row {
                    pid,
                    ppid: 1,
                    starttime: 100,
                    comm: "claude".into(),
                    kind: Kind::Anthropic,
                    cli: "claude",
                    seat: Some((*seat).into()),
                    home: None,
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
                census.by_seat.insert((*seat).into(), vec![pid]);
            }
            census
        };

        let census_slot = std::sync::Arc::new(std::sync::Mutex::new(make_census(
            &["seat-ok-1", "seat-ok-2", "seat-retired", "seat-archived"],
            true,
        )));
        let census_reader = std::sync::Arc::clone(&census_slot);
        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            std::sync::Arc::new(move |_| census_reader.lock().unwrap().clone()),
            std::sync::Arc::new(|| Ok(Vec::new())),
        );

        // 1. All active live seats on live_sha (retired/archived/offline skipped) -> 0 off, 0 unknown.
        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("all-ok reads");
        assert_eq!(r.live_release, live_sha);
        assert_eq!(r.checked, 2);
        assert!(r.off_release.is_empty(), "{r:?}");
        assert!(r.unknown.is_empty(), "{r:?}");

        // 2. A launch record on an old SHA and a seat with none: both run the live client, so neither is off or unread.
        *census_slot.lock().unwrap() = make_census(&["seat-ok-1", "seat-old", "seat-missing"], true);
        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("mixed reads");
        assert_eq!(r.checked, 3);
        assert!(r.off_release.is_empty(), "{r:?}");
        assert!(r.unknown.is_empty(), "{r:?}");
        let fam = fleetd_bones::stack_pass::layers::FamilyReleases { following: 3, ..Default::default() };
        assert_eq!(r.families, vec![("claude-native".to_owned(), fam)]);

        // 2b. The estate's live link gone: nothing reads for any seat, so each is unread with why, never "off".
        std::fs::remove_file(estate.join("live")).unwrap();
        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("reads with no live link");
        assert!(r.off_release.is_empty(), "{r:?}");
        assert_eq!(r.unknown.len(), 3, "{r:?}");
        assert!(r.unknown.iter().all(|(_, why)| why.contains("does not resolve to a release")), "{r:?}");
        std::os::unix::fs::symlink(format!("releases/{live_sha}"), estate.join("live")).unwrap();

        // 3. Unread/incomplete proc census fails closed (Err), never fakes 0 live seats.
        *census_slot.lock().unwrap() = make_census(&[], false);
        assert!(super::read_seat_releases(&seats, Some(&live_sha)).is_err());

        // 4. Unset or malformed live_release fails closed (Err).
        *census_slot.lock().unwrap() = make_census(&["seat-ok-1"], true);
        assert!(super::read_seat_releases(&seats, None).is_err());
        assert!(super::read_seat_releases(&seats, Some("not-a-40-hex-sha")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Layer 4 reads what each seat runs now, not the launch record.
    #[test]
    fn seat_releases_read_each_seats_surfaces_not_its_launch_record() {
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;
        use std::os::unix::fs::symlink;

        let live_sha = "c".repeat(40);
        let old_sha = "d".repeat(40);
        let root = std::env::temp_dir().join(format!("fleet-front-seat-surfaces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("proc")).unwrap();
        let estate = global.join("artifacts/fleet/runtime");
        for sha in [&live_sha, &old_sha] {
            std::fs::create_dir_all(estate.join("releases").join(sha).join("bin")).unwrap();
        }
        symlink(format!("releases/{live_sha}"), estate.join("live")).unwrap();
        let pins = global.join("artifacts/fleet/front-seats");
        std::fs::create_dir_all(&pins).unwrap();
        symlink(estate.join("live"), pins.join("seat-follow")).unwrap();
        symlink(format!("../runtime/releases/{old_sha}"), pins.join("seat-pinned-old")).unwrap();

        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let put = |seat: &str, extra: serde_json::Value| {
            let mut rec = json!({"v": 2, "seat": seat, "harness": "claude-native"}).as_object().cloned().unwrap();
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                rec.insert(k, v);
            }
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        };
        // Tonight's shape: a launch record one release behind, every surface following live.
        put("seat-follow", json!({"release_commit": old_sha}));
        // Launched before launch records carried release_commit, no pin: its hook client is <estate>/live/bin/fleetc.
        put("seat-bare", json!({}));
        // A hook pin naming an old release dir outright still reads stale, record or none.
        put("seat-pinned-old", json!({}));

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (idx, seat) in ["seat-follow", "seat-bare", "seat-pinned-old"].iter().enumerate() {
            let pid = 2000 + idx as i32;
            census.rows.push(Row {
                pid, ppid: 1, starttime: 100, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                seat: Some((*seat).into()), home: None, session: None, session_via: None, attribution: "env",
                family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: None,
                parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert((*seat).into(), vec![pid]);
        }
        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            std::sync::Arc::new(move |_| census.clone()),
            std::sync::Arc::new(|| Ok(Vec::new())),
        );

        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("seat surfaces read");
        assert_eq!(r.checked, 3, "{r:?}");
        let off: Vec<&str> = r.off_release.iter().map(|o| o.0.as_str()).collect();
        assert_eq!(off, vec!["seat-pinned-old"], "only the seat whose hook pin names an old release is off: {r:?}");
        assert!(r.unknown.is_empty(), "a seat with no record reads its hook client's resolution: {r:?}");
        assert_eq!(r.off_release[0].1, old_sha);
        assert_eq!(r.off_release[0].2, "hook pin");

        let fam = fleetd_bones::stack_pass::layers::FamilyReleases { following: 2, off: 1, ..Default::default() };
        assert_eq!(r.families, vec![("claude-native".to_owned(), fam)], "{r:?}");

        // A launch env naming an old release directory outright pins that surface: the seat reads off live.
        std::fs::create_dir_all(root.join("proc/2001")).unwrap();
        std::fs::write(
            root.join("proc/2001/environ"),
            format!("FLEET_CHAT_NAME=seat-bare\0SOME_PLUGIN_DIR={}/releases/{old_sha}/plugins\0", estate.display()),
        )
        .unwrap();
        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("seat surfaces read");
        let off: Vec<(&str, &str)> = r.off_release.iter().map(|o| (o.0.as_str(), o.2.as_str())).collect();
        assert_eq!(off, vec![("seat-bare", "launch env"), ("seat-pinned-old", "hook pin")], "{r:?}");
        // A dangling pin answers from the launch record, the one surface the record still speaks for.
        std::fs::remove_dir_all(estate.join("releases").join(&old_sha)).unwrap();
        let r = super::read_seat_releases(&seats, Some(&live_sha)).expect("seat surfaces read");
        assert!(r.unknown.iter().any(|(s, why)| s == "seat-pinned-old" && why.contains("no launch record")), "{r:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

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

    #[test]
    fn lanefill_read_seat_wires_real_planner_capacity_running_and_tasks() {
        use std::sync::Arc;
        let now = 1_800_000_000.0;
        let root = std::env::temp_dir().join(format!("g5-front-lanefill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fab_dir = root.join("fab");
        let slots_dir = root.join("slots");
        std::fs::create_dir_all(&fab_dir).unwrap();
        std::fs::create_dir_all(&slots_dir).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::json!({
                "tasks.fab_home": fab_dir.to_string_lossy(),
                "planner.slots_dir": slots_dir.to_string_lossy(),
                "subagent_cap.by_family": ["devin-a=4"],
            })
            .to_string(),
        )
        .unwrap();

        // Populate follow.jsonl with 2 open owned rows (P1 + P0) and 1 blocked owned row.
        {
            let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new())
                .unwrap()
                .ledger;
            let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
            let _held = ledger.lock().unwrap();
            for row in [
                serde_json::json!({"id": "task/10", "kind": "task", "state": "open", "owner": "devin-a", "priority": "P1", "created": 100.0}),
                serde_json::json!({"id": "task/11", "kind": "task", "state": "open", "owner": "devin-a", "priority": "P0", "created": 200.0}),
                serde_json::json!({"id": "task/12", "kind": "task", "state": "open", "owner": "devin-a", "priority": "P1", "next": "BLOCKED: waiting on node", "created": 50.0}),
                serde_json::json!({"id": "task/13", "kind": "task", "state": "done", "owner": "devin-a", "priority": "P0", "created": 10.0}),
            ] {
                ledger.append(row.as_object().unwrap()).unwrap();
            }
        }

        let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
        let planner_lock: std::sync::OnceLock<Arc<fleetd_planner::Planner>> = std::sync::OnceLock::new();
        let lane_running: std::sync::OnceLock<fleetd_planner::RunningReader> = std::sync::OnceLock::new();

        // 1. Before planner binds: fails closed naming planner unbound (never the stale "not built" refusal).
        let unbound = super::lanefill_read_seat(&root, "devin-a", now, &planner_lock, &lane_running, &tasks, None);
        assert_eq!(unbound["cap"], serde_json::Value::Null);
        assert_eq!(unbound["under"], serde_json::json!(false));
        let unbound_why = unbound["why"].as_str().unwrap_or("");
        assert!(unbound_why.contains("not bound"), "{unbound}");
        assert!(!unbound_why.contains("not built"), "{unbound}");

        // Bind real Planner.
        let planner = Arc::new(fleetd_planner::Planner::new(&root));
        let _ = planner_lock.set(Arc::clone(&planner));

        // 2. No fresh free-slots memo -> real cap=4, running=null (fail-closed, never guessed 0).
        let no_memo = super::lanefill_read_seat(&root, "devin-a", now, &planner_lock, &lane_running, &tasks, None);
        assert_eq!(no_memo["cap"], serde_json::json!(4), "{no_memo}");
        assert_eq!(no_memo["running"], serde_json::Value::Null, "{no_memo}");
        assert_eq!(no_memo["under"], serde_json::json!(false), "{no_memo}");
        assert!(no_memo["why"].as_str().unwrap_or("").contains("no fresh free-slots memo"), "{no_memo}");

        // 3. Fresh free-slots memo with running=1 -> cap=4, running=1, under=true, board-ordered rows [task/11, task/10],
        //    blocked task/12 held out and explained in `why`.
        let memo_path = fleetd_planner::pace::memo_path(&slots_dir, "devin-a");
        std::fs::write(
            &memo_path,
            serde_json::json!({"v": 1, "seat": "devin-a", "at": now - 10.0, "running": 1}).to_string(),
        )
        .unwrap();
        let under = super::lanefill_read_seat(&root, "devin-a", now, &planner_lock, &lane_running, &tasks, None);
        assert_eq!(under["cap"], serde_json::json!(4), "{under}");
        assert_eq!(under["running"], serde_json::json!(1), "{under}");
        assert_eq!(under["under"], serde_json::json!(true), "{under}");
        assert_eq!(under["queued"], serde_json::json!(true), "{under}");
        assert_eq!(under["rows"], serde_json::json!(["task/11", "task/10"]), "{under}");
        let expected_set = &fleetd_infra::crypto::sha256_hex(b"task/10\ntask/11")[..16];
        assert_eq!(under["queued_set"], serde_json::json!(expected_set), "{under}");
        assert!(under["why"].as_str().unwrap_or("").contains("task/12"), "{under}");

        // 4. Running at cap (4/4) -> under=false.
        std::fs::write(
            &memo_path,
            serde_json::json!({"v": 1, "seat": "devin-a", "at": now - 5.0, "running": 4}).to_string(),
        )
        .unwrap();
        let full = super::lanefill_read_seat(&root, "devin-a", now, &planner_lock, &lane_running, &tasks, None);
        assert_eq!(full["running"], serde_json::json!(4), "{full}");
        assert_eq!(full["under"], serde_json::json!(false), "{full}");

        // 5. Memo carrying subagents.transcript_path delegates running count to lane_running (planner.running_reader()).
        let _ = lane_running.set(Arc::new(|_payload, _now| {
            Ok(std::collections::BTreeMap::from([
                ("a1".to_owned(), Some(true)),
                ("a2".to_owned(), Some(true)),
                ("a3".to_owned(), Some(false)),
            ]))
        }));
        std::fs::write(
            &memo_path,
            serde_json::json!({
                "v": 1,
                "seat": "devin-a",
                "at": now - 2.0,
                "running": 0,
                "subagents": {"transcript_path": "/tmp/fake-session.jsonl"},
            })
            .to_string(),
        )
        .unwrap();
        let via_census = super::lanefill_read_seat(&root, "devin-a", now, &planner_lock, &lane_running, &tasks, None);
        assert_eq!(via_census["running"], serde_json::json!(2), "{via_census}");
        assert_eq!(via_census["under"], serde_json::json!(true), "{via_census}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_seat_releases_caches_unchanged_proc_and_config_surfaces() {
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;
        use std::os::unix::fs::symlink;

        let live_sha = "e".repeat(40);
        let old_sha = "f".repeat(40);
        let root = std::env::temp_dir().join(format!(
            "fleet-front-seat-surfaces-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = root.join("state");
        let estate = root.join("estate");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(estate.join("releases").join(&live_sha)).unwrap();
        std::fs::create_dir_all(estate.join("releases").join(&old_sha)).unwrap();
        symlink(format!("releases/{live_sha}"), estate.join("live")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({ fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy() }).to_string(),
        )
        .unwrap();

        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());

        let env_pad = "E".repeat(64 * 1024);
        let cfg_pad = "C".repeat(64 * 1024);
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        let mut seat_cfg_paths = Vec::new();
        for idx in 0..4i32 {
            let seat = format!("seat-cache-{idx}");
            let pid = 4000 + idx;
            let home = root.join(format!("home-{idx}"));
            std::fs::create_dir_all(&home).unwrap();
            let cfg_path = home.join("settings.json");
            std::fs::write(
                &cfg_path,
                json!({"hooks": {}, "pad": cfg_pad}).to_string(),
            )
            .unwrap();
            seat_cfg_paths.push(cfg_path);

            let pdir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(pdir.join("environ"), format!("PAD={env_pad}\0HOME=/tmp\0")).unwrap();
            std::fs::write(pdir.join("cmdline"), b"claude\0--print\0").unwrap();

            let mut rec = json!({
                "v": 2,
                "seat": seat,
                "harness": "claude-native",
                "config_home": home.to_string_lossy(),
                "release_commit": live_sha,
            })
            .as_object()
            .cloned()
            .unwrap();
            fleetd_seats::record::put_map(&register, &seat, &mut rec).unwrap();

            census.rows.push(Row {
                pid,
                ppid: 1,
                starttime: 98765,
                comm: "claude".into(),
                kind: Kind::Anthropic,
                cli: "claude",
                seat: Some(seat.clone()),
                home: None,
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
            census.by_seat.insert(seat, vec![pid]);
        }

        let census_slot = std::sync::Arc::new(std::sync::Mutex::new(census));
        let census_reader = std::sync::Arc::clone(&census_slot);
        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            proc_root.clone(),
            std::sync::Arc::new(move |_| census_reader.lock().unwrap().clone()),
            std::sync::Arc::new(|| Ok(Vec::new())),
        );

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };

        let c0 = rchar();
        let cold_res = super::read_seat_releases(&seats, Some(&live_sha)).expect("cold read");
        let cold_rchar = rchar().saturating_sub(c0);
        assert_eq!(cold_res.checked, 4);
        assert!(cold_res.off_release.is_empty(), "{cold_res:?}");
        assert!(cold_res.unknown.is_empty(), "{cold_res:?}");
        assert!(
            cold_rchar >= 450_000,
            "cold read must inspect proc environ and config files: {cold_rchar}"
        );

        let w0 = rchar();
        for _ in 0..5 {
            let warm_res = super::read_seat_releases(&seats, Some(&live_sha)).expect("warm read");
            assert_eq!(warm_res.checked, 4);
            assert!(warm_res.off_release.is_empty(), "{warm_res:?}");
            assert!(warm_res.unknown.is_empty(), "{warm_res:?}");
        }
        let warm_rchar = rchar().saturating_sub(w0);
        assert!(
            warm_rchar < 32_768,
            "5 steady-state read_seat_releases calls must hit surface cache (< 32 KiB, got {warm_rchar} B vs cold {cold_rchar} B)"
        );

        // Mutating one seat's hook config to pin an old release invalidates immediately.
        let pinned_path = estate.join("releases").join(&old_sha).join("bin/fleetc");
        std::fs::write(
            &seat_cfg_paths[0],
            json!({"hooks": {"PreToolUse": pinned_path.to_string_lossy()}}).to_string(),
        )
        .unwrap();
        let after_cfg = super::read_seat_releases(&seats, Some(&live_sha)).expect("after cfg change");
        assert_eq!(after_cfg.off_release.len(), 1, "{after_cfg:?}");
        assert_eq!(after_cfg.off_release[0].0, "seat-cache-0");
        assert_eq!(after_cfg.off_release[0].1, old_sha);

        // Changing a process starttime (PID reuse) invalidates the proc cache immediately.
        {
            let mut g = census_slot.lock().unwrap();
            g.rows[1].starttime = 99999;
        }
        let pdir1 = proc_root.join("4001");
        std::fs::write(
            pdir1.join("environ"),
            format!("PATH={}/bin\0", estate.join("releases").join(&old_sha).display()),
        )
        .unwrap();
        let after_pid = super::read_seat_releases(&seats, Some(&live_sha)).expect("after pid reuse");
        assert_eq!(after_pid.off_release.len(), 2, "{after_pid:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_session_sizes_reads_live_transcripts_skips_retired_and_fails_closed_on_unread_census() {
        use fleetd_bones::stack_pass::Read;
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;

        let root = std::env::temp_dir().join(format!(
            "fleet-front-session-sizes-shared-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let state_root = root.join("state");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(global.join("settings.json"), "{}").unwrap();
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("launch"))
            .with_global_dir(global.clone());

        let active_home = root.join("home-active");
        let transcript_dir = active_home.join("projects/-w-demo");
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let transcript_path = transcript_dir.join("sess-1234.jsonl");
        std::fs::write(&transcript_path, "x".repeat(4321)).unwrap();

        let missing_home = root.join("home-missing");
        std::fs::create_dir_all(&missing_home).unwrap();

        for (seat, rec_json) in [
            (
                "seat-active",
                json!({"v": 2, "seat": "seat-active", "harness": "claude-native", "config_home": active_home.to_string_lossy(), "session": "sess-1234"}),
            ),
            (
                "seat-missing",
                json!({"v": 2, "seat": "seat-missing", "harness": "claude-native", "config_home": missing_home.to_string_lossy(), "session": "sess-none"}),
            ),
            (
                "seat-retired",
                json!({"v": 2, "seat": "seat-retired", "harness": "claude-native", "config_home": active_home.to_string_lossy(), "session": "sess-1234", "retired": true}),
            ),
        ] {
            let mut rec = rec_json.as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }

        let make_row = |pid: i32, seat: &str| Row {
            pid,
            ppid: 1,
            starttime: 1000,
            comm: "claude".into(),
            kind: Kind::Anthropic,
            cli: "claude",
            seat: Some(seat.into()),
            home: None,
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
        };
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat) in [(5001i32, "seat-active"), (5002i32, "seat-missing"), (5003i32, "seat-retired")] {
            census.rows.push(make_row(pid, seat));
            census.by_seat.insert(seat.into(), vec![pid]);
        }

        let slot = std::sync::Arc::new(std::sync::Mutex::new(census));
        let reader = std::sync::Arc::clone(&slot);
        let seats = std::sync::Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            proc_root,
            std::sync::Arc::new(move |_| reader.lock().unwrap().clone()),
            std::sync::Arc::new(|| Ok(Vec::new())),
        ));

        match super::read_session_sizes(&seats) {
            Read::Known(sizes) => {
                assert_eq!(sizes.len(), 2, "retired seat must be skipped: {sizes:?}");
                let active = sizes.iter().find(|s| s.seat == "seat-active").expect("active seat");
                assert_eq!(active.session, "sess-1234");
                assert_eq!(active.bytes, Read::Known(4321));
                let missing = sizes.iter().find(|s| s.seat == "seat-missing").expect("missing seat");
                assert!(matches!(missing.bytes, Read::Unread(_)), "{missing:?}");
            }
            other => panic!("expected Read::Known, got {other:?}"),
        }

        // Unread environ fails closed.
        slot.lock().unwrap().sources.insert(Source::Environ, SourceState::Unreadable("denied".into()));
        assert!(matches!(super::read_session_sizes(&seats), Read::Unread(_)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_process_binding_beats_config_and_same_family_order() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_planner::pools::Pool;
        use fleetd_planner::settings::Settings;
        use serde_json::json;

        let s = Settings::empty();
        let row = json!({"cli":"codex", "home":"/fixture/second"});
        let binding = super::token_binding(std::slice::from_ref(&row), Some("/fixture/first"), None, &s);
        assert_eq!(binding, Read::Known(super::TokenBinding::Account("second".to_owned())));
        let account = Read::Known("second".to_owned());
        let room = Pool { family: "codex".into(), members: vec!["second".into()], quota_known: true,
            remaining_pct: Some(42.0), ..Pool::default() };
        let spent = Pool { members: vec!["first".into()], spent: true, remaining_pct: Some(0.0), ..room.clone() };
        let read = |pools: Vec<Pool>| super::token_pool_from_account(&account, Some("codex"), None, &Ok(pools), &s, 1_000.0);
        assert_eq!(read(vec![spent.clone(), room.clone()]), Read::Known(PoolState::Room));
        assert_eq!(read(vec![room.clone(), spent.clone()]), Read::Known(PoolState::Room));
        assert!(matches!(read(vec![spent]), Read::Unread(_)));
        assert!(matches!(read(vec![room.clone(), room]), Read::Unread(_)));
        assert!(matches!(super::token_binding(&[row, json!({"cli":"codex", "home":"/fixture/first"})], None, None, &s), Read::Unread(_)));
        assert!(matches!(super::token_binding(&[json!({})], None, None, &s), Read::Unread(_)));
    }

    #[test]
    fn tokens_folded_login_is_exact_and_proxy_home_is_not_a_login() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_planner::pools::Pool;
        use fleetd_planner::settings::Settings;
        use serde_json::json;

        let s = Settings::empty();
        let login = "fixture@example.invalid";
        let digest = fleetd_planner::credhomes::login_digest(login);
        let mut p = Pool { family: "claude".into(), members: vec!["opaque".into()], quota_known: true,
            remaining_pct: Some(30.0), ..Pool::default() };
        p.room.insert("member_logins".into(), json!({(digest): "opaque"}));
        let pools = Ok(vec![p]);
        let account = Read::Known(login.to_owned());
        assert_eq!(super::token_pool_from_account(&account, Some("claude"), None, &pools, &s, 1_000.0), Read::Known(PoolState::Room));
        assert!(matches!(super::token_pool_from_account(&account, Some("codex"), None, &pools, &s, 1_000.0), Read::Unread(_)));
        let proxy = json!({"cli":"claude", "provider":"proxy", "home":"/fixture/opaque"});
        assert!(matches!(super::token_binding(&[proxy], None, None, &s), Read::Unread(_)));
    }

    #[test]
    fn tokens_floor_cannot_prove_depletion_and_sample_is_not_onset() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_planner::pools::Pool;
        use fleetd_planner::settings::Settings;
        use serde_json::json;

        let s = Settings::empty();
        let account = Read::Known("second".to_owned());
        let mut p = Pool { family: "codex".into(), members: vec!["second".into()], quota_known: true,
            measured_at: Some(100.0), reset_h: Some(1.0), ..Pool::default() };
        let read = |p: &Pool| super::token_pool_from_account(&account, Some("codex"), None, &Ok(vec![p.clone()]), &s, 1_000.0);
        assert!(matches!(read(&p), Read::Unread(_)));
        p.past_reset_unread.push(("other".into(), None));
        p.remaining_pct = Some(12.0);
        assert_eq!(read(&p), Read::Known(PoolState::Room));
        p.remaining_pct = Some(0.0);
        assert!(matches!(read(&p), Read::Unread(_)));
        p.spent = true;
        assert!(matches!(read(&p), Read::Unread(_)));
        p.past_reset_unread.clear();
        assert_eq!(read(&p), Read::Known(PoolState::Walled { since: None, reset_stated: true }));
        let park = json!({"phase":"parked", "observed_at":20.0, "parked_at":30.0, "reset_at":300.0});
        assert_eq!(super::token_pool_from_account(&account, None, park.as_object(), &Err("unavailable".into()), &s, 1_000.0),
            Read::Known(PoolState::Walled { since: Some(30.0), reset_stated: true }));
    }

    #[test]
    fn live_maslow_stack_composition_renders_all_ten_layers_from_front_producers() {
        use fleetd_bones::stack_pass::{layers, look};
        use std::sync::Arc;
        let root = std::env::temp_dir().join(format!(
            "fleet-front-maslow-live-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state");
        let pc = state.join("powercompact");
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&pc).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        std::fs::write(state.join("autoswitch.log"), "ok\n").unwrap();
        std::fs::write(
            pc.join("s1.manifest.json"),
            serde_json::json!({
                "v": 1, "session_id": "s1", "seat": "w1", "compact_epoch": "1",
                "carry_attempt": "1", "witness_sha": "abc", "captured_at": now - 60.0
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(pc.join("s1.consumed.json"), serde_json::json!({"seen": ["1:1"]}).to_string()).unwrap();
        std::fs::write(
            state.join("sensor-trust.json"),
            serde_json::json!({
                "v": 1,
                "sensors": {
                    "hub.hook_p99": {"version": "hook-p99-1:judge-1", "state": "disagree"}
                }
            })
            .to_string(),
        )
        .unwrap();

        let bones = fleetd_bones::Bones::start(&root).unwrap();
        let hub = look::mount(&bones, look::Roots::live(), None, None, None).unwrap();
        let seats = Arc::new(super::seats_duty(&root, &root, &chat_dir));
        let planner = Arc::new(fleetd_planner::Planner::new(&root));
        let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
        let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(
            Arc::clone(&seats),
            &root,
            &root,
            std::path::Path::new("/proc"),
        ));
        let chat = Arc::new(
            fleetd_chat::ChatDuty::new(&chat_dir, &root)
                .with_settings_root(&root)
                .with_census(Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>, std::path::Path::new("/proc")),
        );
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&root, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);
        let (t_g, t_s, t_p, t_t, t_set) = (root.clone(), Arc::clone(&seats), Arc::clone(&planner), Arc::clone(&tasks), setting);
        let (c_s, c_b, c_c) = (Arc::clone(&seats), chat.beacon_reader(Arc::clone(&census_reads)), Arc::clone(&chat));
        let (m_g, e_g) = (root.clone(), root.clone());
        let sz_s = Arc::clone(&seats);
        let sources = layers::Sources {
            tokens: Some(layers::source(move |_, n| super::read_tokens_reading(&t_g, &t_s, &t_p, &t_t, &t_set, n))),
            comms: Some(layers::source(move |_, n| super::read_comms_seats(&c_s, &c_b, &c_c, n))),
            memory: Some(layers::source(move |s, n| Ok(fleetd_bones::stack_pass::read_memory(&m_g, &s.needs, 1 << 20, n)))),
            session_sizes: Some(layers::source(move |_, _| Ok(super::read_session_sizes(&sz_s)))),
            esteem: Some(layers::source(move |_, _| Ok(fleetd_bones::stack_pass::read_esteem(&e_g, 1 << 20)))),
            ..Default::default()
        };
        layers::mount(&bones, &hub, sources).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(layers::LOOK).map_or(0, |j| j.runs) < 1 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(bones.job(layers::LOOK).map_or(0, |j| j.runs) >= 1, "layers look never ran");

        let ans = bones.cli(&["q".into(), "stack".into()]);
        assert_eq!(ans.rc, 0, "{ans:?}");
        let out = ans.lines.join("\n");
        for (i, name) in ["hub", "fab", "land", "live", "routes", "tokens", "comms", "memory", "esteem", "work"].iter().enumerate() {
            let prefix = format!("{} {:<7}", i + 1, name);
            assert!(ans.lines.iter().any(|l| l.starts_with(&prefix)), "missing {prefix:?} in:\n{out}");
        }
        assert!(ans.lines.iter().any(|l| l.starts_with("8 memory") && l.contains("OK")), "memory should be OK:\n{out}");
        assert!(ans.lines.iter().any(|l| l.starts_with("9 esteem") && l.contains("BROKEN")), "esteem should be BROKEN:\n{out}");
        assert!(out.contains("hub.hook_p99"), "esteem must name disagreeing sensor:\n{out}");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_now() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    fn read_tokens_for_rows_at(
        tag: &str,
        now: f64,
        task_rows: &[serde_json::Value],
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
            "wall_park": {
                "phase": "parked",
                "observed_at": now - 910.0,
                "parked_at": now - 900.0,
                "reset_at": now + 3600.0,
            }
        })
        .as_object()
        .cloned()
        .unwrap();
        fleetd_seats::record::put_map(&register, "seat-a", &mut rec).unwrap();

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

        let mut ledger = String::new();
        for row in task_rows {
            ledger.push_str(&serde_json::to_string(row).unwrap());
            ledger.push('\n');
        }
        std::fs::write(global.join("follow.jsonl"), ledger).unwrap();

        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).expect("tokens reading");
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        let seat = reading
            .seats
            .into_iter()
            .find(|s| s.seat == "seat-a")
            .expect("seat-a in tokens reading");
        let _ = std::fs::remove_dir_all(&root);
        (seat, judged)
    }

    #[test]
    fn tokens_reroute_held_only_is_not_runnable_work_or_proof_of_reroute() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let rows = [
            json!({
                "id": "task/1", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "placed": {"state": "held", "seat": "seat-b", "why": "waiting on seat-b"}
            }),
            json!({
                "id": "task/2", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_001.0, "by": "lead", "owner": "seat-a",
                "placed": {"state": "held", "seat": null, "why": "deliberately held"}
            }),
        ];
        let (seat, judged) = read_tokens_for_rows_at("held-only", now, &rows);
        assert_eq!(seat.has_work, Read::Known(false), "held rows are excluded from runnable work: {seat:?}");
        assert_ne!(seat.rerouted, Read::Known(true), "held rows must not count as proof of reroute: {seat:?}");
        assert_eq!(judged.state, LayerState::Ok, "held-only walled seat with stated reset rests: {judged:?}");
    }

    #[test]
    fn tokens_reroute_all_runnable_placed_or_picked_on_different_seat_is_ok() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let future = now + 3600.0;
        let placed_rows = [
            json!({
                "id": "task/10", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "placed": {"state": "held", "seat": "seat-c", "why": "held"}
            }),
            json!({
                "id": "task/11", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_001.0, "by": "lead", "owner": "seat-a",
                "refs": ["claimed:seat-b"],
                "placed": {"state": "placed", "seat": "seat-b", "until": future}
            }),
        ];
        let (seat, judged) = read_tokens_for_rows_at("all-placed", now, &placed_rows);
        assert_eq!(seat.has_work, Read::Known(true), "{seat:?}");
        assert_eq!(seat.rerouted, Read::Known(true), "{seat:?}");
        assert_eq!(judged.state, LayerState::Ok, "{judged:?}");

        let picked_rows = [
            json!({
                "id": "task/12", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "placed": {"state": "held", "seat": "seat-a", "why": "held"}
            }),
            json!({
                "id": "task/13", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_001.0, "by": "lead", "owner": "seat-a",
                "refs": ["claimed:seat-b"],
                "placed": {"state": "picked", "seat": "seat-b", "until": future}
            }),
            json!({
                "id": "task/14", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_002.0, "by": "lead", "owner": "seat-a",
                "refs": ["claimed:seat-c"],
                "placed": {"state": "placed", "seat": "seat-c", "until": future}
            }),
        ];
        let (seat, judged) = read_tokens_for_rows_at("all-picked", now, &picked_rows);
        assert_eq!(seat.has_work, Read::Known(true), "{seat:?}");
        assert_eq!(seat.rerouted, Read::Known(true), "{seat:?}");
        assert_eq!(judged.state, LayerState::Ok, "{judged:?}");
    }

    #[test]
    fn tokens_reroute_mixed_transferred_and_unplaced_is_unmeasured() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let rows = [
            json!({
                "id": "task/20", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "refs": ["claimed:seat-b"],
                "placed": {"state": "placed", "seat": "seat-b", "until": now + 3600.0}
            }),
            json!({
                "id": "task/21", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_001.0, "by": "lead", "owner": "seat-a"
            }),
        ];
        let (seat, judged) = read_tokens_for_rows_at("mixed-unplaced", now, &rows);
        assert_eq!(seat.has_work, Read::Known(true), "{seat:?}");
        assert!(matches!(seat.rerouted, Read::Unread(_)), "unknown custody must be unread, not false: {seat:?}");
        assert_eq!(judged.state, LayerState::Unmeasured, "mixed unknown custody must judge UNMEASURED, never BROKEN: {judged:?}");
    }

    #[test]
    fn tokens_reroute_mixed_transferred_and_same_seat_claim_is_broken() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let future = now + 3600.0;
        for state in ["picked", "placed"] {
            let rows = [
                json!({
                    "id": "task/30", "kind": "task", "state": "open", "ev": "add",
                    "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                    "refs": ["claimed:seat-b"],
                    "placed": {"state": "placed", "seat": "seat-b", "until": future}
                }),
                json!({
                    "id": "task/31", "kind": "task", "state": "open", "ev": "add",
                    "at": 1_796_000_001.0, "by": "lead", "owner": "seat-a",
                    "refs": ["claimed:seat-a"],
                    "placed": {"state": state, "seat": "seat-a", "until": future}
                }),
            ];
            let (seat, judged) = read_tokens_for_rows_at(&format!("mixed-same-{state}"), now, &rows);
            assert_eq!(seat.has_work, Read::Known(true), "{state}: {seat:?}");
            assert_eq!(seat.rerouted, Read::Known(false), "same-seat {state} is positive non-transfer evidence: {seat:?}");
            assert_eq!(judged.state, LayerState::Broken, "same-seat {state} past grace must judge BROKEN: {judged:?}");
        }
    }

    #[test]
    fn tokens_reroute_owner_retained_without_placement_is_unmeasured() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let rows = [json!({
            "id": "task/40", "kind": "task", "state": "open", "ev": "add",
            "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a"
        })];
        let (seat, judged) = read_tokens_for_rows_at("owner-retained", now, &rows);
        assert_eq!(seat.has_work, Read::Known(true), "{seat:?}");
        assert!(matches!(seat.rerouted, Read::Unread(_)), "owner retained without placement is unread: {seat:?}");
        assert_eq!(judged.state, LayerState::Unmeasured, "{judged:?}");
    }

    #[test]
    fn tokens_reroute_no_seat_is_unread_never_transferred() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let future = now + 3600.0;
        let cases = [
            ("empty-seat", json!(["claimed:"]), json!({"state": "placed", "seat": "", "until": future})),
            ("missing-seat", json!(["claimed:seat-b"]), json!({"state": "placed", "until": future})),
            ("blank-seat", json!(["claimed:   "]), json!({"state": "picked", "seat": "   ", "until": future})),
        ];
        for (tag, refs, placed) in cases {
            let rows = [json!({
                "id": "task/50", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "refs": refs,
                "placed": placed
            })];
            let (seat, judged) = read_tokens_for_rows_at(tag, now, &rows);
            assert_eq!(seat.has_work, Read::Known(true), "{tag}: {seat:?}");
            assert!(matches!(seat.rerouted, Read::Unread(_)), "{tag} must be unread, never Known(true): {seat:?}");
            assert_eq!(judged.state, LayerState::Unmeasured, "{tag}: {judged:?}");
        }
    }

    #[test]
    fn tokens_reroute_absent_or_mismatched_claim_ref_is_unread() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let future = now + 3600.0;
        let cases = [
            (
                "absent-refs-placed",
                None,
                json!({"state": "placed", "seat": "seat-b", "until": future}),
            ),
            (
                "absent-refs-picked",
                None,
                json!({"state": "picked", "seat": "seat-b", "until": future}),
            ),
            (
                "mismatched-refs-placed",
                Some(json!(["claimed:someone-else"])),
                json!({"state": "placed", "seat": "seat-b", "until": future}),
            ),
            (
                "mismatched-refs-picked",
                Some(json!(["claimed:someone-else"])),
                json!({"state": "picked", "seat": "seat-b", "until": future}),
            ),
            (
                "absent-refs-same-seat",
                None,
                json!({"state": "placed", "seat": "seat-a", "until": future}),
            ),
        ];
        for (tag, refs, placed) in cases {
            let mut row = json!({
                "id": "task/60", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "placed": placed
            });
            if let Some(refs) = refs {
                row.as_object_mut().unwrap().insert("refs".into(), refs);
            }
            let (seat, judged) = read_tokens_for_rows_at(tag, now, &[row]);
            assert_eq!(seat.has_work, Read::Known(true), "{tag}: {seat:?}");
            assert!(
                matches!(seat.rerouted, Read::Unread(_)),
                "{tag} without matching claimed: ref must be unread: {seat:?}"
            );
            assert_eq!(judged.state, LayerState::Unmeasured, "{tag}: {judged:?}");
        }
    }

    #[test]
    fn tokens_reroute_missing_or_expired_until_is_unread() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let cases = [
            (
                "missing-until",
                "seat-b",
                json!({"state": "placed", "seat": "seat-b"}),
            ),
            (
                "null-until",
                "seat-b",
                json!({"state": "picked", "seat": "seat-b", "until": null}),
            ),
            (
                "expired-until-picked",
                "seat-b",
                json!({"state": "picked", "seat": "seat-b", "until": now - 1.0}),
            ),
            (
                "boundary-until-placed",
                "seat-b",
                json!({"state": "placed", "seat": "seat-b", "until": now}),
            ),
            (
                "expired-until-same-seat",
                "seat-a",
                json!({"state": "placed", "seat": "seat-a", "until": now - 1.0}),
            ),
        ];
        for (tag, holder, placed) in cases {
            let rows = [json!({
                "id": "task/65", "kind": "task", "state": "open", "ev": "add",
                "at": 1_796_000_000.0, "by": "lead", "owner": "seat-a",
                "refs": [format!("claimed:{holder}")],
                "placed": placed
            })];
            let (seat, judged) = read_tokens_for_rows_at(tag, now, &rows);
            assert_eq!(seat.has_work, Read::Known(true), "{tag}: {seat:?}");
            assert!(
                matches!(seat.rerouted, Read::Unread(_)),
                "{tag} with missing or lapsed until must be unread: {seat:?}"
            );
            assert_eq!(judged.state, LayerState::Unmeasured, "{tag}: {judged:?}");
        }
    }

    #[test]
    fn tokens_reroute_explicit_release_is_unread() {
        use fleetd_bones::stack_pass::{LayerState, Read};
        use serde_json::json;

        let now = test_now();
        let future = now + 3600.0;
        let cases = [
            (
                "released-ref-dropped",
                json!(["place:listed"]),
                json!({
                    "key": "role-coder-task/70",
                    "role": "coder",
                    "seat": "seat-b",
                    "by": "lead",
                    "at": now - 600.0,
                    "until": future,
                    "state": "released",
                    "released": now - 10.0,
                    "why": "handing back",
                    "released_by": "seat-b"
                }),
            ),
            (
                "released-stale-ref",
                json!(["place:listed", "claimed:seat-b"]),
                json!({
                    "key": "role-coder-task/71",
                    "role": "coder",
                    "seat": "seat-b",
                    "by": "lead",
                    "at": now - 600.0,
                    "until": future,
                    "state": "released",
                    "released": now - 10.0,
                    "why": "handing back",
                    "released_by": "seat-b"
                }),
            ),
        ];
        for (tag, refs, placed) in cases {
            let rows = [json!({
                "id": "task/70", "kind": "task", "state": "open", "ev": "release",
                "at": now - 10.0, "by": "seat-b", "owner": "seat-a",
                "refs": refs,
                "placed": placed
            })];
            let (seat, judged) = read_tokens_for_rows_at(tag, now, &rows);
            assert_eq!(seat.has_work, Read::Known(true), "{tag}: {seat:?}");
            assert!(
                matches!(seat.rerouted, Read::Unread(_)),
                "{tag} explicit release must be unread: {seat:?}"
            );
            assert_eq!(judged.state, LayerState::Unmeasured, "{tag}: {judged:?}");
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
    fn tokens_layer6_resolves_claude_native_hashed_account_to_anthropic_pool() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-claude-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let alpha_email = "alpha-fixture@example.invalid";
        let max_email = "max-fixture@example.invalid";
        write_tokens_pool_fixture(&root, now, alpha_email, max_email, false);

        // Two generic directory basenames ("home" and "fleet-claude-home") whose .claude.json holds the real login.
        let alpha_home = root.join("profiles/uuid-1/home");
        let max_home = root.join("homes/fleet-claude-home");
        std::fs::create_dir_all(&alpha_home).unwrap();
        std::fs::create_dir_all(&max_home).unwrap();
        std::fs::write(alpha_home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": alpha_email}}).to_string()).unwrap();
        std::fs::write(max_home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": max_email}}).to_string()).unwrap();

        let global = root.join("_global");
        let state_root = root.join("state");
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        // Seat in a different project whose live process home is logged into alpha-claude-team -> must follow live process login.
        let mut rec1 = json!({
            "v": 2, "seat": "land-claude", "family": "claude", "harness": "claude-native",
            "project": "fleet-main", "config_home": alpha_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "land-claude", &mut rec1).unwrap();
        let mut rec2 = json!({
            "v": 2, "seat": "seats-claude", "family": "claude", "harness": "claude-native",
            "project": "fleet-main", "config_home": max_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "seats-claude", &mut rec2).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        census.rows.push(make_census_row(6001, "land-claude", Kind::Anthropic, "claude", Some(alpha_home.to_string_lossy().into_owned())));
        census.rows.push(make_census_row(6002, "seats-claude", Kind::Anthropic, "claude", Some(max_home.to_string_lossy().into_owned())));
        census.by_seat.insert("land-claude".into(), vec![6001]);
        census.by_seat.insert("seats-claude".into(), vec![6002]);

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
        let land = reading.seats.iter().find(|s| s.seat == "land-claude").unwrap();
        let seats_exp = reading.seats.iter().find(|s| s.seat == "seats-claude").unwrap();
        assert_eq!(land.account, Read::Known(fleetd_planner::credhomes::login_digest(alpha_email)), "{land:?}");
        assert_eq!(land.pool, Read::Known(PoolState::Room), "{land:?}");
        assert_eq!(seats_exp.account, Read::Known(fleetd_planner::credhomes::login_digest(max_email)), "{seats_exp:?}");
        assert_eq!(seats_exp.pool, Read::Known(PoolState::Room), "{seats_exp:?}");
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        assert_eq!(judged.state, LayerState::Ok, "{judged:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_layer6_resolves_agy_ambient_account_and_fails_closed_when_unmeasured() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        for (tag, with_agy_usage, expect_room) in [("ambient-live", true, true), ("no-agy-record", false, false)] {
            let root = std::env::temp_dir().join(format!(
                "fleet-front-tokens-agy-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
            ));
            let _ = std::fs::remove_dir_all(&root);
            write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", with_agy_usage);

            let global = root.join("_global");
            let state_root = root.join("state");
            let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
                .with_global_dir(global.clone());
            let mut rec = json!({
                "v": 2,
                "seat": "seat-agy",
                "family": "gemini-agy",
                "harness": "vendor-cli",
                "project": "fleet-main",
                "model": "gemini-4-neon-high",
                "agent_cmd": "/usr/local/bin/agy --dangerously-skip-permissions --model gemini-4-neon-high"
            }).as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&register, "seat-agy", &mut rec).unwrap();

            let mut census = Census::default();
            census.sources.insert(Source::ProcListing, SourceState::Read);
            census.sources.insert(Source::Environ, SourceState::Read);
            census.rows.push(make_census_row(6101, "seat-agy", Kind::Vendor, "vendor", None));
            census.by_seat.insert("seat-agy".into(), vec![6101]);

            let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
                root.join("proc"),
                Arc::new(move |_| census.clone()),
                Arc::new(|| Ok(Vec::new())),
            );
            let planner = fleetd_planner::Planner::new(&global);
            let tasks = fleetd_tasks::Tasks::open(&global);
            let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
            let setting = super::residentpasses::Setting::from_duty(settings_duty);

            let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
            let agy = reading.seats.iter().find(|s| s.seat == "seat-agy").unwrap();
            let judged = tokens_row(&reading, &NeedsSettings::default(), now);
            if expect_room {
                assert_eq!(agy.account, Read::Known(fleetd_planner::credhomes::login_digest("acct2")), "{tag}: {agy:?}");
                assert_eq!(agy.pool, Read::Known(PoolState::Room), "{tag}: {agy:?}");
                assert_eq!(judged.state, LayerState::Ok, "{tag}: {judged:?}");
            } else {
                assert!(matches!(agy.pool, Read::Unread(_)) || matches!(agy.account, Read::Unread(_)), "{tag}: {agy:?}");
                assert_eq!(judged.state, LayerState::Unmeasured, "{tag}: {judged:?}");
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn tokens_layer6_resolves_devin_split_free_and_paid_meters() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-devin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", false);

        let global = root.join("_global");
        let state_root = root.join("state");
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut free_rec = json!({
            "v": 2, "seat": "devin-free", "family": "devin", "harness": "vendor-cli",
            "cli": "devin", "model": "devin/swe-2-flash", "config_home": "/fixture/devin-cli/config"
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "devin-free", &mut free_rec).unwrap();
        // The seat switched models. A stale pool name must not hide the wall on the meter it now draws.
        let mut paid_rec = json!({
            "v": 2, "seat": "devin-paid", "family": "devin", "harness": "vendor-cli",
            "pool": "devin pool, Devin's status API reads plan Pro (free-limit meter)",
            "cli": "devin", "model": "devin/deepseek-v4.1-flash-1214", "config_home": "/fixture/devin-cli/config"
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "devin-paid", &mut paid_rec).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        census.rows.push(make_census_row(6201, "devin-free", Kind::Vendor, "vendor", None));
        census.rows.push(make_census_row(6202, "devin-paid", Kind::Vendor, "vendor", None));
        census.by_seat.insert("devin-free".into(), vec![6201]);
        census.by_seat.insert("devin-paid".into(), vec![6202]);

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
        let free = reading.seats.iter().find(|s| s.seat == "devin-free").unwrap();
        let paid = reading.seats.iter().find(|s| s.seat == "devin-paid").unwrap();
        assert_eq!(free.pool, Read::Known(PoolState::Room), "{free:?}");
        assert_eq!(paid.pool, Read::Known(PoolState::Walled { since: None, reset_stated: true }), "{paid:?}");
        // Resting on walled paid meter with no owned work and stated reset -> Layer 6 OK.
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        assert_eq!(judged.state, LayerState::Ok, "{judged:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_layer6_past_walled_until_is_not_a_stated_reset() {
        use fleetd_bones::stack_pass::{
            tokens_row, LayerState, NeedsSettings, PoolState, Read, TokenSeat, TokensReading,
        };
        use fleetd_planner::pools::Pool;
        use serde_json::json;

        let now = 1_797_860_000.0;
        let mut past = Pool {
            family: "devin".into(),
            members: vec!["pro".into()],
            quota_known: true,
            spent: true,
            remaining_pct: Some(0.0),
            ..Pool::default()
        };
        past.room.insert("walled_until".into(), json!(now - 60.0));
        assert_eq!(
            super::pool_state_of(&past, now),
            Read::Known(PoolState::Walled { since: None, reset_stated: false }),
            "a lapsed walled_until must not count as a stated future reset"
        );
        let reading = TokensReading {
            seats: vec![TokenSeat {
                seat: "devin-paid".into(),
                account: Read::Known("pro".into()),
                pool: super::pool_state_of(&past, now),
                has_work: Read::Known(false),
                rerouted: Read::Known(false),
            }],
            switch_last: Read::Known(None),
        };
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        assert_eq!(judged.state, LayerState::Broken, "spent pool with lapsed walled_until must break Layer 6: {judged:?}");

        // Boundary walled_until == now is also not in the future (matches planner's > now rule).
        past.room.insert("walled_until".into(), json!(now));
        assert_eq!(
            super::pool_state_of(&past, now),
            Read::Known(PoolState::Walled { since: None, reset_stated: false })
        );

        // Future walled_until still counts as a stated reset.
        past.room.insert("walled_until".into(), json!(now + 3600.0));
        assert_eq!(
            super::pool_state_of(&past, now),
            Read::Known(PoolState::Walled { since: None, reset_stated: true })
        );
    }

    #[test]
    fn tokens_layer6_resolves_proxy_provider_pool_and_fails_closed_when_unread_or_unmetered() {
        use fleetd_bones::stack_pass::{PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-proxy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", false);

        // Even when the dummy claude proxy home carries a Claude email, proxy seats must bind to their proxy provider pool.
        let proxy_home = root.join("proxy/claude");
        std::fs::create_dir_all(&proxy_home).unwrap();
        std::fs::write(proxy_home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "a@example.invalid"}}).to_string()).unwrap();

        let global = root.join("_global");
        let state_root = root.join("state");
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, fam) in [
            ("proxy-codex", "codex"),
            ("proxy-deepseek", "deepseek"),
            ("proxy-savant", "savant"),
        ] {
            let mut rec = json!({
                "v": 2, "seat": seat, "family": fam, "harness": "claude-proxy",
                "config_home": proxy_home.to_string_lossy()
            }).as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }
        // Proxy seat with no family -> provider is UNKNOWN -> must fail closed.
        let mut unknown_rec = json!({
            "v": 2, "seat": "proxy-unknown", "harness": "claude-proxy",
            "config_home": proxy_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "proxy-unknown", &mut unknown_rec).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        let ph = Some(proxy_home.to_string_lossy().into_owned());
        for (pid, seat) in [(6301, "proxy-codex"), (6302, "proxy-deepseek"), (6303, "proxy-savant"), (6304, "proxy-unknown")] {
            census.rows.push(make_census_row(pid, seat, Kind::Anthropic, "claude", ph.clone()));
            census.by_seat.insert(seat.into(), vec![pid]);
        }

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
        let codex = reading.seats.iter().find(|s| s.seat == "proxy-codex").unwrap();
        let ds = reading.seats.iter().find(|s| s.seat == "proxy-deepseek").unwrap();
        let savant = reading.seats.iter().find(|s| s.seat == "proxy-savant").unwrap();
        let unk = reading.seats.iter().find(|s| s.seat == "proxy-unknown").unwrap();

        assert_eq!(codex.pool, Read::Known(PoolState::Room), "{codex:?}");
        assert!(matches!(ds.pool, Read::Unread(ref why) if why.contains("unread or stale")), "unread deepseek pool must fail closed: {ds:?}");
        assert!(matches!(savant.pool, Read::Unread(_)), "unmetered savant family must fail closed: {savant:?}");
        assert!(matches!(unk.account, Read::Unread(_)), "unknown proxy provider must fail closed: {unk:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_layer6_missing_claude_login_fails_closed_as_unmeasured() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-unidentified-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", false);

        // Unidentified claude home (.claude.json without oauthAccount) + logged-in email absent from every pool.
        let demo_home = root.join("homes/demo-claude");
        let outsider_home = root.join("homes/outsider");
        std::fs::create_dir_all(&demo_home).unwrap();
        std::fs::create_dir_all(&outsider_home).unwrap();
        std::fs::write(demo_home.join(".claude.json"), json!({"hasCompletedOnboarding": true}).to_string()).unwrap();
        std::fs::write(outsider_home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "nobody@example.invalid"}}).to_string()).unwrap();

        let global = root.join("_global");
        let state_root = root.join("state");
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut out_rec = json!({
            "v": 2, "seat": "outsider-claude", "family": "claude", "harness": "claude-native",
            "config_home": outsider_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "outsider-claude", &mut out_rec).unwrap();

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        let mut demo_row = make_census_row(6401, "demo-claude", Kind::Anthropic, "claude", Some(demo_home.to_string_lossy().into_owned()));
        demo_row.family_env = Some("claude".into());
        census.rows.push(demo_row);
        census.rows.push(make_census_row(6402, "outsider-claude", Kind::Anthropic, "claude", Some(outsider_home.to_string_lossy().into_owned())));
        census.by_seat.insert("demo-claude".into(), vec![6401]);
        census.by_seat.insert("outsider-claude".into(), vec![6402]);

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
        let demo = reading.seats.iter().find(|s| s.seat == "demo-claude").unwrap();
        let outsider = reading.seats.iter().find(|s| s.seat == "outsider-claude").unwrap();
        assert!(
            matches!(demo.account, Read::Unread(ref why) if why.contains("no login account")),
            "unidentified demo-claude must fail closed on missing login: {demo:?}"
        );
        assert!(matches!(outsider.pool, Read::Unread(_)), "outsider email not in any pool must fail closed on pool: {outsider:?}");
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        assert_eq!(judged.state, LayerState::Unmeasured, "{judged:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_layer6_tier3_always_on_seat_without_pool_keeps_layer_green_while_non_tier3_fails_closed() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-tier3-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", false);

        let global = root.join("_global");
        let state_root = root.join("state");
        std::fs::create_dir_all(global.join("token-board")).unwrap();
        std::fs::write(
            global.join("token-board/tier-table.json"),
            json!({
                "meters": [
                    {
                        "match": {"seat": "demo-qwen-2"},
                        "tier": "always-on",
                        "why": "local model with no vendor quota pool",
                        "source": "owner"
                    },
                    {
                        "match": {"pool": "local-alt pool (unmetered)"},
                        "tier": "always-on",
                        "why": "local unmetered family",
                        "source": "owner"
                    },
                    {
                        "match": {"seat": "paid-scheduled-seat"},
                        "tier": "scheduled",
                        "why": "paid scheduled tier",
                        "source": "owner"
                    }
                ]
            }).to_string(),
        ).unwrap();

        let proxy_home = root.join("proxy/claude");
        std::fs::create_dir_all(&proxy_home).unwrap();
        std::fs::write(proxy_home.join(".claude.json"), json!({"hasCompletedOnboarding": true}).to_string()).unwrap();

        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, fam) in [("demo-qwen-2", "qwen4"), ("local-alt-seat", "local-alt")] {
            let mut rec = json!({
                "v": 2, "seat": seat, "family": fam, "harness": "claude-proxy",
                "config_home": proxy_home.to_string_lossy()
            }).as_object().cloned().unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }

        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        let ph = Some(proxy_home.to_string_lossy().into_owned());
        for (pid, seat) in [(6501, "demo-qwen-2"), (6502, "local-alt-seat")] {
            census.rows.push(make_census_row(pid, seat, Kind::Anthropic, "claude", ph.clone()));
            census.by_seat.insert(seat.into(), vec![pid]);
        }

        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let planner = fleetd_planner::Planner::new(&global);
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        let reading = super::read_tokens_reading(&global, &seats, &planner, &tasks, &setting, now).unwrap();
        let qwen = reading.seats.iter().find(|s| s.seat == "demo-qwen-2").unwrap();
        let alt = reading.seats.iter().find(|s| s.seat == "local-alt-seat").unwrap();
        assert_eq!(qwen.pool, Read::Known(PoolState::Room), "tier-3 always-on seat with no pool must read Room: {qwen:?}");
        assert_eq!(alt.pool, Read::Known(PoolState::Room), "tier-3 always-on unmetered family must read Room: {alt:?}");
        let judged = tokens_row(&reading, &NeedsSettings::default(), now);
        assert_eq!(judged.state, LayerState::Ok, "tier-3 always-on seats with no pool keep Layer 6 green: {judged:?}");

        // Non-tier-3 scheduled seat with no pool + tier-3 seat with active wall_park (no reset) MUST still fail/break.
        let mut sched_rec = json!({
            "v": 2, "seat": "paid-scheduled-seat", "family": "paid-unmetered", "harness": "claude-proxy",
            "config_home": proxy_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "paid-scheduled-seat", &mut sched_rec).unwrap();
        let mut parked_rec = json!({
            "v": 2, "seat": "demo-qwen-2", "family": "qwen4", "harness": "claude-proxy",
            "config_home": proxy_home.to_string_lossy(),
            "wall_park": {"phase": "parked", "parked_at": now - 60.0}
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "demo-qwen-2", &mut parked_rec).unwrap();

        let mut census2 = Census::default();
        census2.sources.insert(Source::ProcListing, SourceState::Read);
        census2.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat) in [(6501, "demo-qwen-2"), (6503, "paid-scheduled-seat")] {
            census2.rows.push(make_census_row(pid, seat, Kind::Anthropic, "claude", ph.clone()));
            census2.by_seat.insert(seat.into(), vec![pid]);
        }
        let seats2 = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| census2.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let reading2 = super::read_tokens_reading(&global, &seats2, &planner, &tasks, &setting, now).unwrap();
        let sched = reading2.seats.iter().find(|s| s.seat == "paid-scheduled-seat").unwrap();
        let qwen_parked = reading2.seats.iter().find(|s| s.seat == "demo-qwen-2").unwrap();
        assert!(matches!(sched.pool, Read::Unread(_)), "non-tier-3 scheduled seat without pool must stay Unread: {sched:?}");
        assert_eq!(
            qwen_parked.pool,
            Read::Known(PoolState::Walled { since: Some(now - 60.0), reset_stated: false }),
            "parked tier-3 seat with no reset must still report Walled: {qwen_parked:?}"
        );
        let judged2 = tokens_row(&reading2, &NeedsSettings::default(), now);
        assert_eq!(judged2.state, LayerState::Broken, "walled without reset must break Layer 6: {judged2:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tokens_layer6_resolves_scheduled_ocgo_seats_via_vendor_meter_and_fails_closed_when_walled_or_unread() {
        use fleetd_bones::stack_pass::{tokens_row, LayerState, NeedsSettings, PoolState, Read};
        use fleetd_seats::census::{Census, Kind, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let now = test_now();
        let root = std::env::temp_dir().join(format!(
            "fleet-front-tokens-ocgo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_tokens_pool_fixture(&root, now, "a@example.invalid", "b@example.invalid", false);

        let global = root.join("_global");
        let state_root = root.join("state");
        std::fs::create_dir_all(global.join("token-board")).unwrap();
        // Both ocgo seats are tier-2 scheduled (NOT tier-3 always-on): they MUST read their live vendor meter.
        std::fs::write(
            global.join("token-board/tier-table.json"),
            json!({
                "meters": [
                    {"match": {"pool": "ocgo-alpha-ds41f pool"}, "tier": "scheduled", "why": "paid ocgo", "source": "owner"},
                    {"match": {"pool": "seat ocgo-beta-ds41f"}, "tier": "scheduled", "why": "paid ocgo", "source": "owner"},
                    {"match": {"pool": "opencodeGo pool"}, "tier": "scheduled", "why": "paid ocgo", "source": "owner"}
                ]
            }).to_string(),
        ).unwrap();

        // Pane-host stub has unavailable deepseek & errored opencodeGo; usage-stated has 747h-old expired opencode-go
        // and 25h-old expired per-seat walls; vendor-usage.json has the fresh live 23% opencode-go reading.
        std::fs::write(
            global.join(".state/longtail-usage.json"),
            json!({
                "v": 1,
                "at": now - 30.0,
                "families": {
                    "deepseek": {"provider": "deepseek", "status": "unavailable", "error": null, "updated_at": now - 30.0, "buckets": [], "windows": []},
                    "opencodeGo": {"provider": "opencodeGo", "status": "error", "error": "key rejected", "updated_at": now - 30.0, "buckets": [], "windows": []}
                }
            }).to_string(),
        ).unwrap();
        let write_vendor = |left: Option<f64>, reset_at: Option<f64>, why: Option<&str>| {
            let acct = match left {
                Some(l) => json!({
                    "left_pct": l,
                    "used_pct": 100.0 - l,
                    "reset_at": reset_at,
                    "window_min": 43200,
                    "windows": [{"label": "monthly", "used_percent": 100.0 - l, "reset_at": reset_at, "window_min": 43200}],
                    "why": null
                }),
                None => json!({"left_pct": null, "used_pct": null, "reset_at": null, "window_min": null, "windows": [], "why": why.unwrap_or("http_401")}),
            };
            std::fs::write(
                global.join(".state/vendor-usage.json"),
                json!({
                    "v": 1,
                    "at": now - 60.0,
                    "providers": {
                        "opencode-go": {
                            "pool": "opencodeGo",
                            "kind": "api-key",
                            "families": ["deepseek"],
                            "accounts": {"oc_sk_...acct1": acct},
                            "why": null
                        }
                    },
                    "why": null
                }).to_string(),
            ).unwrap();
        };
        write_vendor(Some(23.0), Some(now + 86400.0), None);
        let stale_rows = [
            json!({"v": 1, "family": "opencode-go", "account": "acct-a", "window": "monthly", "used_pct": 100.0,
                   "resets_at": now - 100000.0, "read_at": now - 747.0 * 3600.0, "source": "owner-paste", "by": "lead",
                   "seats": ["ocgo-alpha-ds41f", "ocgo-beta-ds41f"]}),
            json!({"v": 1, "family": "ocgo-alpha-ds41f", "account": "ocgo-alpha-ds41f", "window": "weekly", "used_pct": 100.0,
                   "resets_at": now - 72000.0, "read_at": now - 25.0 * 3600.0, "source": "programmatic", "by": "vendorread",
                   "seats": ["ocgo-alpha-ds41f"]}),
        ];
        std::fs::write(
            global.join(".state/usage-stated.jsonl"),
            stale_rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        ).unwrap();

        let proxy_home = root.join("proxy/claude");
        std::fs::create_dir_all(&proxy_home).unwrap();
        std::fs::write(proxy_home.join(".claude.json"), json!({"hasCompletedOnboarding": true}).to_string()).unwrap();
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut r1 = json!({
            "v": 2, "seat": "ocgo-alpha-ds41f", "family": "deepseek", "provider": "opencode-go",
            "harness": "claude-proxy", "config_home": proxy_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        let mut r2 = json!({
            "v": 2, "seat": "ocgo-beta-ds41f", "family": "deepseek",
            "harness": "claude-proxy", "config_home": proxy_home.to_string_lossy()
        }).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "ocgo-alpha-ds41f", &mut r1).unwrap();
        fleetd_seats::record::put_map(&register, "ocgo-beta-ds41f", &mut r2).unwrap();

        let ph = Some(proxy_home.to_string_lossy().into_owned());
        let make_census = move || {
            let mut c = Census::default();
            c.sources.insert(Source::ProcListing, SourceState::Read);
            c.sources.insert(Source::Environ, SourceState::Read);
            for (pid, seat) in [(6601, "ocgo-alpha-ds41f"), (6602, "ocgo-beta-ds41f")] {
                c.rows.push(make_census_row(pid, seat, Kind::Anthropic, "claude", ph.clone()));
                c.by_seat.insert(seat.into(), vec![pid]);
            }
            c
        };
        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| make_census()),
            Arc::new(|| Ok(Vec::new())),
        );
        let tasks = fleetd_tasks::Tasks::open(&global);
        let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
        let setting = super::residentpasses::Setting::from_duty(settings_duty);

        // 1. Fresh live vendor meter (23% left) -> both scheduled seats read Room and Layer 6 is OK.
        let planner_ok = fleetd_planner::Planner::new(&global);
        let reading_ok = super::read_tokens_reading(&global, &seats, &planner_ok, &tasks, &setting, now).unwrap();
        for name in ["ocgo-alpha-ds41f", "ocgo-beta-ds41f"] {
            let s = reading_ok.seats.iter().find(|s| s.seat == name).unwrap();
            assert_eq!(s.pool, Read::Known(PoolState::Room), "{name} must read live opencodeGo pool: {s:?}");
        }
        assert_eq!(tokens_row(&reading_ok, &NeedsSettings::default(), now).state, LayerState::Ok);

        // 2. Vendor meter walls (0% left, no reset stated) -> Layer 6 MUST break honestly.
        write_vendor(Some(0.0), None, None);
        let planner_walled = fleetd_planner::Planner::new(&global);
        let reading_walled = super::read_tokens_reading(&global, &seats, &planner_walled, &tasks, &setting, now).unwrap();
        assert_eq!(
            tokens_row(&reading_walled, &NeedsSettings::default(), now).state,
            LayerState::Broken,
            "walled opencodeGo pool with no reset must break Layer 6: {reading_walled:?}"
        );

        // 3. Vendor meter fails (http_401, quota_known false) -> Layer 6 MUST fail closed as Unmeasured.
        write_vendor(None, None, Some("http_401"));
        let planner_err = fleetd_planner::Planner::new(&global);
        let reading_err = super::read_tokens_reading(&global, &seats, &planner_err, &tasks, &setting, now).unwrap();
        assert_eq!(
            tokens_row(&reading_err, &NeedsSettings::default(), now).state,
            LayerState::Unmeasured,
            "unreadable opencodeGo vendor meter must stay Unmeasured: {reading_err:?}"
        );

        // 4. Fresh per-seat stated wall on one seat while pool still has 23% -> walled seat sees Walled, sibling sees Room.
        write_vendor(Some(23.0), Some(now + 86400.0), None);
        // vendorread::state_walls uses the model family, with one account per seat.
        let stated = |seat: &str, used: f64, age: f64| json!({
            "v": 1, "family": "deepseek", "account": seat, "window": "weekly", "used_pct": used,
            "resets_at": now + 3600.0, "read_at": now - age, "source": "programmatic", "by": "vendorread",
            "seats": [seat]
        });
        let fresh_wall = stated("ocgo-alpha-ds41f", 100.0, 60.0);
        let released = stated("ocgo-beta-ds41f", 77.0, 60.0);
        std::fs::write(global.join(".state/usage-stated.jsonl"), format!("{fresh_wall}\n{released}\n")).unwrap();
        let planner_one_wall = fleetd_planner::Planner::new(&global);
        let reading_one_wall = super::read_tokens_reading(&global, &seats, &planner_one_wall, &tasks, &setting, now).unwrap();
        let s1 = reading_one_wall.seats.iter().find(|s| s.seat == "ocgo-alpha-ds41f").unwrap();
        let s2 = reading_one_wall.seats.iter().find(|s| s.seat == "ocgo-beta-ds41f").unwrap();
        assert_eq!(
            s1.pool,
            Read::Known(PoolState::Walled { since: None, reset_stated: true }),
            "fresh per-seat vendorread wall must not be masked by sibling key headroom: {s1:?}"
        );
        assert_eq!(s2.pool, Read::Known(PoolState::Room), "unwalled sibling still reads Room: {s2:?}");

        // A fresh account cannot renew its sibling's expired wall either.
        let expired = stated("ocgo-beta-ds41f", 100.0, 25.0 * 3600.0);
        std::fs::write(global.join(".state/usage-stated.jsonl"), format!("{fresh_wall}\n{expired}\n")).unwrap();
        let planner_mixed = fleetd_planner::Planner::new(&global);
        let mixed = super::read_tokens_reading(&global, &seats, &planner_mixed, &tasks, &setting, now).unwrap();
        let beta = mixed.seats.iter().find(|s| s.seat == "ocgo-beta-ds41f").unwrap();
        assert_eq!(beta.pool, Read::Known(PoolState::Room), "the expired sibling still reads its live meter");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autoqueue_land_cmd_sets_fleet_fab_homes_and_disables_git_prompt() {
        use std::collections::BTreeMap;
        use std::ffi::OsStr;

        let root = std::env::temp_dir().join(format!(
            "fleet-front-autoqueue-cmd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let scripts = repo.join("scripts");
        let queue_dir = root.join("queue");
        let fleet_home = root.join("estate").join(".fleet");
        let fab_home = root.join("estate").join(".fab");
        for dir in [&scripts, &queue_dir, &fleet_home, &fab_home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let script = scripts.join("land");
        std::fs::write(
            &script,
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             if [ -n \"${FLEET_HOME:-}\" ] && [ -z \"${FAB_HOME:-}\" ]; then\n\
               echo 'land: FLEET_HOME is set without FAB_HOME' >&2\n\
               exit 2\n\
             fi\n\
             printf 'FLEET_HOME=%s\\nFAB_HOME=%s\\nGIT_TERMINAL_PROMPT=%s\\nSEAT=%s\\nTIP=%s\\n' \\\n\
               \"${FLEET_HOME:-}\" \"${FAB_HOME:-}\" \"${GIT_TERMINAL_PROMPT:-}\" \"${FLEET_SEAT:-}\" \"${2:-}\"\n",
        )
        .unwrap();

        let tip = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut cmd = super::autoqueue_land_cmd(&script, &repo, tip, &queue_dir, "seat-auto", &fleet_home, &fab_home);

        assert_eq!(cmd.get_program(), OsStr::new("bash"));
        assert_eq!(cmd.get_current_dir(), Some(repo.as_path()));
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec![script.to_string_lossy().into_owned(), "--queue".to_owned(), tip.to_owned()]);

        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|val| val.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(
            envs.get("FLEET_HOME"),
            Some(&Some(fleet_home.to_string_lossy().into_owned())),
            "auto-queue land door must explicitly set FLEET_HOME: {envs:?}"
        );
        assert_eq!(
            envs.get("FAB_HOME"),
            Some(&Some(fab_home.to_string_lossy().into_owned())),
            "auto-queue land door must pair FAB_HOME with FLEET_HOME: {envs:?}"
        );
        assert_eq!(
            envs.get("GIT_TERMINAL_PROMPT"),
            Some(&Some("0".to_owned())),
            "auto-queue land door must disable interactive git prompts: {envs:?}"
        );
        assert_eq!(envs.get("LAND_QUEUE_DIR"), Some(&Some(queue_dir.to_string_lossy().into_owned())));
        assert_eq!(envs.get("FLEET_CHAT_NAME"), Some(&Some("seat-auto".to_owned())));
        assert_eq!(envs.get("FLEET_SEAT"), Some(&Some("seat-auto".to_owned())));
        assert_eq!(envs.get("LAND_QUEUE_WAIT_S"), Some(&Some("240".to_owned())));

        let got = fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(got.code(), Some(0), "stub door failed: {} {}", got.out_text(), got.err_text());
        let out = got.out_text();
        assert!(out.contains(&format!("FLEET_HOME={}", fleet_home.display())), "{out}");
        assert!(out.contains(&format!("FAB_HOME={}", fab_home.display())), "{out}");
        assert!(out.contains("GIT_TERMINAL_PROMPT=0"), "{out}");
        assert!(out.contains("SEAT=seat-auto"), "{out}");
        assert!(out.contains(&format!("TIP={tip}")), "{out}");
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

    #[test]
    fn comms_layer7_excludes_stray_resting_and_noise_while_catching_deaf_and_real_unanswered() {
        use fleetd_bones::stack_pass::{comms_row, LayerState, NeedsSettings, Read};
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;
        use std::os::unix::fs::MetadataExt;
        use std::sync::Arc;

        let now = 1_797_200_000.0;
        let root = std::env::temp_dir().join(format!(
            "fleet-front-comms-l7-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = root.join("state");
        let chat_dir = global.join("chat");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();

        // Register 3 seats (healthy-seat, rest-seat, deaf-seat); leave stray-demo UNROSTERED!
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, harness) in [("healthy-seat", "vendor-cli"), ("rest-seat", "claude"), ("deaf-seat", "claude")] {
            let mut rec = json!({
                "v": 2,
                "seat": seat,
                "harness": harness,
                "ts": "2026-12-10T00:00:00Z",
            })
            .as_object()
            .cloned()
            .unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }
        fleetd_seats::wake::rest::mark(
            &global,
            "rest-seat",
            "owner paused",
            "owner",
            "owner",
            Some(now + 3600.0),
            now,
        )
        .unwrap();

        let make_row = |pid: i32, seat: &str| Row {
            pid,
            ppid: 1,
            starttime: 1000 + pid as u64,
            comm: "codex".into(),
            kind: Kind::Codex,
            cli: "codex",
            seat: Some(seat.into()),
            home: Some("/fixture/acct".into()),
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
        };
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat) in [(6001, "healthy-seat"), (6002, "rest-seat"), (6003, "deaf-seat"), (6004, "stray-demo")] {
            census.rows.push(make_row(pid, seat));
            census.by_seat.insert(seat.into(), vec![pid]);
        }

        let seats = Arc::new(
            fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone())).with_runtime(
                proc_root.clone(),
                Arc::new(move |_| census.clone()),
                Arc::new(|| Ok(Vec::new())),
            ),
        );
        let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(
            Arc::clone(&seats),
            &global,
            &state_root,
            &proc_root,
        ));
        let chat = Arc::new(
            fleetd_chat::ChatDuty::new(&chat_dir, &global)
                .with_settings_root(&global)
                .with_census(
                    Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>,
                    &proc_root,
                ),
        );
        chat.store().ensure_dirs().unwrap();

        // Roster with healthy-seat, rest-seat, deaf-seat, peer-seat
        let mut roster = serde_json::Map::new();
        for s in ["healthy-seat", "rest-seat", "deaf-seat", "peer-seat"] {
            roster.insert(s.into(), json!({"last_seen": 1_797_150_000.0}));
        }
        std::fs::write(chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        // Populate noise rows for healthy-seat:
        // 1. Machine/service broadcasts (`bones`, `fab-queue-alarm-native`) older than 1800s (even unread!)
        // 2. Already-seen plain `@healthy-seat` mention from peer-seat older than 1800s
        // 3. Closed meld outcome row (`MELD OUTCOME: ... [DONE]`)
        let main_path = chat.store().room_path("main");
        std::fs::write(
            &main_path,
            format!(
                "{}\n{}\n{}\n{}\n",
                json!({"id": "svc-1", "from": "bones", "ts": "2026-12-10T00:00:00Z", "text": "@healthy-seat [ACT] service notice"}),
                json!({"id": "svc-2", "from": "fab-queue-alarm-native", "ts": "2026-12-10T00:01:00Z", "text": "@healthy-seat queue alarm"}),
                json!({"id": "seen-plain", "from": "peer-seat", "ts": "2026-12-10T00:02:00Z", "text": "@healthy-seat thanks for the update"}),
                json!({"id": "meld-done", "from": "peer-seat", "ts": "2026-12-10T00:03:00Z", "text": "@healthy-seat MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
            ),
        )
        .unwrap();

        // Closed minted meld room with an old `[MELD-INVITE]` to healthy-seat
        let closed_meld = chat.store().room_path("meld-1797000000-done");
        std::fs::write(
            &closed_meld,
            format!(
                "{}\n{}\n{}\n",
                json!({"id": "m-seed", "from": "peer-seat", "ts": "2026-12-10T00:00:00Z", "text": "@healthy-seat [MELD-INVITE e:1] [MELD-SEED e:1] topic: test [HOLD]"}),
                json!({"id": "m-done-1", "from": "peer-seat", "ts": "2026-12-10T00:05:00Z", "meld_marker": "DONE", "text": "[MELD e:1] MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
                json!({"id": "m-done-2", "from": "healthy-seat", "ts": "2026-12-10T00:06:00Z", "meld_marker": "DONE", "text": "[MELD e:1] MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
            ),
        )
        .unwrap();

        // Baselined DM row for healthy-seat
        let dm = fleetd_chat::store::dm_room("healthy-seat");
        let dm_path = chat.store().room_path(&dm);
        if let Some(p) = dm_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let dm_line = format!(
            "{}\n",
            json!({"id": "dm-base", "from": "peer-seat", "dm": "healthy-seat", "ts": "2026-12-10T00:00:00Z", "text": "[ACT] old pre-join dm"})
        );
        std::fs::write(&dm_path, &dm_line).unwrap();
        let meta = std::fs::metadata(&dm_path).unwrap();
        let cur_path = chat.store().cursor_path(&dm, "healthy-seat");
        if let Some(p) = cur_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &cur_path,
            json!({"dev": meta.dev(), "ino": meta.ino(), "off": meta.len(), "base": meta.len()}).to_string(),
        )
        .unwrap();

        let beacons = chat.beacon_reader(Arc::clone(&census_reads));
        let got = super::read_comms_seats(&seats, &beacons, &chat, now).expect("read_comms_seats");
        let names: Vec<&str> = got.iter().map(|s| s.seat.as_str()).collect();
        assert!(!names.contains(&"stray-demo"), "unrostered stray process must be excluded: {names:?}");
        let healthy = got.iter().find(|s| s.seat == "healthy-seat").expect("healthy-seat");
        assert_eq!(
            healthy.oldest_unanswered_at,
            Read::Known(None),
            "service/seen-plain/closed-meld/baselined rows must not break Layer 7: {healthy:?}"
        );
        let resting = got.iter().find(|s| s.seat == "rest-seat").expect("rest-seat");
        assert_eq!(resting.wake, Read::Known("RESTING".into()), "resting seat must read RESTING: {resting:?}");
        let deaf = got.iter().find(|s| s.seat == "deaf-seat").expect("deaf-seat");
        assert_eq!(deaf.wake, Read::Known("DEAF".into()), "non-resting seat without beacon must stay DEAF: {deaf:?}");

        // Healthy + resting alone must pass comms_row!
        let ok_only = comms_row(&[healthy.clone(), resting.clone()], &NeedsSettings::default(), now);
        assert_eq!(ok_only.state, LayerState::Ok, "healthy + resting seats must pass Layer 7: {ok_only:?}");
        // Adding non-resting deaf-seat must fail comms_row!
        let broken = comms_row(&got, &NeedsSettings::default(), now);
        assert_eq!(broken.state, LayerState::Broken, "non-resting DEAF seat must still break Layer 7: {broken:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn comms_layer7_keeps_a_registered_seat_whose_record_does_not_read() {
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        use serde_json::json;
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!(
            "fleet-front-comms-l7-unreadable-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = root.join("state");
        let proc_root = root.join("proc");
        for d in [global.join("seats"), state_root.join("seats"), global.join("chat"), proc_root.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for seat in ["ok-seat", "broken-seat"] {
            let mut rec = json!({"v": 2, "seat": seat, "harness": "claude", "ts": "2026-12-10T00:00:00Z"})
                .as_object()
                .cloned()
                .unwrap();
            fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        }
        let broken_path = state_root.join("seats").join("broken-seat.json");
        std::fs::remove_file(&broken_path).unwrap();
        std::fs::create_dir(&broken_path).unwrap();

        let make_row = |pid: i32, seat: &str| Row {
            pid, ppid: 1, starttime: 1000 + pid as u64, comm: "codex".into(), kind: Kind::Codex, cli: "codex",
            seat: Some(seat.into()), home: Some("/fixture/acct".into()), session: None, session_via: None,
            attribution: "env", family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None,
            leader: None, parent_pid: None, headless: false, child: false,
        };
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat) in [(7001, "ok-seat"), (7002, "broken-seat"), (7003, "stray-demo")] {
            census.rows.push(make_row(pid, seat));
            census.by_seat.insert(seat.into(), vec![pid]);
        }
        let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, Some(global.join("chat"))).with_runtime(
            proc_root.clone(),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        );
        let records_dropped_broken = !seats.records().unwrap().contains_key("broken-seat");
        let register_kept_broken = seats.registered_names().unwrap().contains("broken-seat");
        let names = super::live_seat_names(&seats);
        let _ = std::fs::remove_dir_all(&root);
        assert!(records_dropped_broken, "broken-seat record must fail to read so the test exercises unreadable records");
        assert!(register_kept_broken, "broken-seat must stay listed by Register::names");
        let names = names.expect("live seat names");
        assert!(names.contains(&"ok-seat".to_owned()), "{names:?}");
        assert!(names.contains(&"broken-seat".to_owned()), "a registered seat whose record does not read is still judged: {names:?}");
        assert!(!names.contains(&"stray-demo".to_owned()), "a process the register never named is skipped: {names:?}");
    }
}
