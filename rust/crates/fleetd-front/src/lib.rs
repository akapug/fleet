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
pub mod landfab;
pub mod landtasks;
pub mod landtell;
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
    let settings_duty = Arc::new(fleetd_store::SettingsDuty::new_at(global, state_root));
    let mut seams = rename_seams::production(global, state_root, chat_dir);
    seams.moves = Some(rename_seams::moves(Arc::clone(&rename_tasks), Arc::clone(&settings_duty)));
    let seats = Arc::new(seats_duty(global, state_root, chat_dir).with_rename_seams(seams));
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
    seats.bind_seed_readers(seed_row_reader(chat_dir, state_root, global), seed_task_reader(Arc::downgrade(&tasks)));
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
    resident(&bones, global, state_root, chat_dir)?;
    let recovery_bones = Arc::clone(&bones);
    let recovery_reader: fleetd_actuators::obligation_digest::RecoveryReader = Arc::new(move || {
        Ok(fleetd_actuators::obligation_digest::obligation_rows(&recovery_bones.held_obligations()))
    });
    let recovery_settings_bones = Arc::clone(&bones);
    let recovery_setting: fleetd_actuators::resident::Setting = Arc::new(move |key: &str| {
        recovery_settings_bones.settings().raw(key).cloned().unwrap_or(serde_json::Value::Null)
    });
    let recovery_skip = undercap_recovery_skip(chat.store().clone());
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
    let planner = Arc::new(fleetd_planner::Planner::with(global, fleetd_planner::board::Sources {
        live: Some(Arc::new(move |names: &[String]| verdicts.verdicts(names))),
        // Each board hands the fold its filter, so only the rows it reads are copied (the held, owned or ranked rows).
        tasks: Some(Arc::new(move |select: &fleetd_tasks::Select<'_>| fold.select(|pick| select(pick)))),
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
            body: Box::new(fleetd_planner::proxywall::WallPass::new(global).with_page(wall_page(&bones, &seats, chat_dir, state_root))),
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
    residentpasses::mount_beacon_pass(&bones, &residentpasses::Roots { global: global.to_path_buf(), state_root: state_root.to_path_buf(), chat_dir: chat_dir.to_path_buf(), seats: Arc::clone(&seats), push: residentpasses::owner_push_door(global) }, Arc::clone(&chat), &fleet_setting)?;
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
        Some(chatseam::seam(chat)),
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
    seats.bind_hook_compact(Arc::new(fleetd_hooks::powercompact::hook_compact));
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
            stack_layer_sources(global, state_root, &fleet_setting, &keeper, &fab_home, &seats, promise_sample),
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
        fleetd_bones::stack_pass::wake::mount_kill(
            &bones,
            landtell::bones(chat_dir, state_root),
            &hub,
            std::path::Path::new("/proc"),
            std::process::id(),
            kill,
            Some(mains),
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
    let live_rows = seats
        .live_rows_read()
        .ok_or_else(|| "the process census did not read complete, so live seat releases are unread".to_owned())?;
    let records = seats.records()?;
    let mut checked = 0u64;
    let mut off_release = Vec::new();
    let mut unknown = Vec::new();
    let mut families: std::collections::BTreeMap<String, fleetd_bones::stack_pass::layers::FamilyReleases> = Default::default();
    for (seat, rows) in live_rows {
        if rows.is_empty() {
            continue;
        }
        let rec = records.get(&seat);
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
        let family = match text(rec.and_then(|r| r.get("cli"))).or_else(|| text(rows.first().and_then(|r| r.get("cli")))) {
            Some(cli) if harness == "vendor-cli" => format!("{harness}/{cli}"),
            _ => harness,
        };
        let count = families.entry(family).or_default();
        let pids: Vec<i64> = rows.iter().filter_map(|r| r.get("pid").and_then(serde_json::Value::as_i64)).collect();
        match seats.seat_release_surfaces(&seat, rec, &pids) {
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

fn stack_layer_sources(
    global: &Path,
    state_root: &Path,
    fleet_setting: &residentpasses::Setting,
    keeper: &fleetd_gates::watch::Held,
    fab_home: &Path,
    seats: &Arc<fleetd_seats::SeatsDuty>,
    planner: readiness::Sample,
) -> fleetd_bones::stack_pass::layers::Sources {
    use fleetd_bones::stack_pass::layers::{self, source, Census, DefaultOffCensus, OverdueSwitch, RetryRecord, Sources};
    use fleetd_gates::watch::queue_metrics;
    use serde_json::Value;
    let repo = tick::expand(&fleet_setting.text("release.follow.repo").unwrap_or_default(), global);
    let release = phase::own_release_root().and_then(|r| r.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    let routes_global = global.to_path_buf();
    // The routes layer excuses a client socket timeout whose caller the front answered after it: the calls this front
    // recorded, and the identities that name each seat's principal and seat ids.
    let retries = std::sync::Mutex::new(RetryRecord::new(recorder::Paths::for_front(global, state_root).folder));
    let (ids_root, ids_global) = (state_root.to_path_buf(), global.to_path_buf());
    let identities: std::sync::OnceLock<auth::Identities> = std::sync::OnceLock::new();
    let land_repo = repo.clone();
    let census_src = fleetd_console::console_board::ConsoleSources::live(global);
    let keeper_main = Arc::clone(keeper);
    let fab_main = fab_home.to_path_buf();
    let off_settings = fleet_setting.clone();
    let meter = readiness::Meter::new(global, &repo, release.clone(), fleet_setting.clone(), planner);
    let seats_for_releases = Arc::clone(seats);
    let seat_release_sha = release.clone();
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

fn bnw(bones: &fleetd_bones::Bones, tasks: &Arc<fleetd_tasks::Tasks>, global: &Path, state_root: &Path, chat_dir: &Path, fab_home: Option<&Path>) -> Result<(), String> {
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

/// Recovery-digest filter for composed `fleetd-front`: suppress `"recovery: obligation idle-seat-cap/... is overdue"`
/// DMs whenever the owner has already answered (`done` or `blocked`) that wake DM in the chat ack ledger.
pub fn undercap_recovery_skip(
    store: fleetd_chat::store::ChatStore,
) -> fleetd_actuators::obligation_digest::ObligationFilter {
    let acks = fleetd_tasks::resident::idleseat::BlockerAcks::from_store(store);
    Arc::new(move |owner: &str, id: &str| {
        if !id.starts_with(fleetd_bones::seat_passes::lifecycle::IDLE_SEAT_CAP_PREFIX) {
            return Ok(false);
        }
        acks.obligation_answered(owner, id)
    })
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
        let modes: fleetd_tasks::resident::lanecap::Modes = Arc::new(move |now| {
            let sample = fleetd_planner::reading::modes_sample_at(&modes_root, now);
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
    let names: fleetd_tasks::resident::lanefill::Names = Arc::new(move |families: &[String]| {
        let records = register.records().unwrap_or_default();
        records.into_iter().filter(|(_, rec)| {
            let word = |k: &str| rec.get(k).and_then(serde_json::Value::as_str).unwrap_or_default().to_lowercase();
            fleetd_seats::recipe::turn_source(&word("harness")) == fleetd_seats::recipe::TURN_DRIVER
                && families.iter().any(|pat| fleetd_bones::lane_passes::fnmatch_case(pat, &word("family")))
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
        lanefill_read_seat(&lf_root, seat, now, &lanefill_planner, &lf_running, &lf_tasks, ask_re.as_ref())
    });
    let (lead_seats, lead_setting) = (Arc::clone(seats), setting.clone());
    let lead: fleetd_tasks::resident::lanefill::Lead = Arc::new(move |seat: &str| {
        let record = lead_seats.records()?.remove(seat).unwrap_or_default();
        Ok(lead_seats.lead_for(&record, &|key| lead_setting.found(key)))
    });
    let fill = fleetd_tasks::resident::lanefill::Binds { names, read, waker: None, tell: landtell::bones(chat_dir, state_root), lead };
    fleetd_tasks::resident::lanefill::mount(bones, global, fill).map_err(|e| format!("duty 8 lane-fill: {e}"))?;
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
    // One shared projection cache: every owed read reuses the projection while the authority
    // stands unchanged instead of re-running the owed index's catch-up per clock tick.
    let cache = Arc::new(fleetd_chat::pending::ProjectionCache::new());
    let (s, st, c) = (Arc::clone(&store), Arc::clone(&settings), Arc::clone(&cache));
    let owed: Owed = Arc::new(move |seat: &str| {
        let view = fleetd_chat::pending::Pending { store: &s, settings: &st };
        view.owed_pairs_cached(&c, seat, None)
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
fn wall_page(bones: &Arc<fleetd_bones::Bones>, seats: &Arc<fleetd_seats::SeatsDuty>, chat_dir: &Path, state_root: &Path)
             -> fleetd_planner::proxywall::Page {
    let (b, seats, tell) = (Arc::clone(bones), Arc::clone(seats), landtell::bones(chat_dir, state_root));
    Arc::new(move |seat: &str, text: &str, key: &str| {
        let record = seats.records()?.remove(seat).unwrap_or_default();
        let setting = |k: &str| b.settings().raw(k).cloned();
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
            let seams = fleetd_seats::walldoor::Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &page };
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

fn resident(bones: &Arc<fleetd_bones::Bones>, global: &Path, state_root: &Path, chat_dir: &Path) -> Result<(), String> {
    use fleetd_actuators::resident as d14;
    let b = Arc::clone(bones);
    let setting: d14::Setting = Arc::new(move |key: &str| b.settings().raw(key).cloned().unwrap_or(serde_json::Value::Null));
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
                let store = server::take_identity_store(&root, settings.stop_poll, until, None)?;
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
                eprintln!("fleetd: start: {e}, after the gate opened, and the socket has no front: {why}");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("fleetd: start: {e}");
                std::process::exit(1);
            }
        };
        let accepting = Arc::clone(&front);
        let serving = std::thread::Builder::new().name("fleetd-accept".into()).spawn(move || {
            let served = accepting.serve();
            if !accepting.closing() {
                eprintln!("fleetd: serve: the accept loop ended with no stop ({served:?})");
                std::process::exit(1);
            }
        });
        if let Err(e) = serving {
            eprintln!("fleetd: no thread to accept on: {e}");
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
        if signal != ControlSignal::Reload {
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
        let sources = super::stack_layer_sources(&global, &state_root, &fleet_setting, &keeper, &fab_home, &seats, Default::default());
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
}
