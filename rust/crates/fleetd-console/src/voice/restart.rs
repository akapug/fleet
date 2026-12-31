//! What a console takes up after a start: his last sentence without an answer, and questions that are still out.

use super::answers::{deliver_room_reply_talk, say_unanswered, ReplyStyle};
use super::briefing::LiveDigest;
use super::call_record::OpenQuestion;
use super::call_sheet::CallSheetStore;
use super::front::{gate_of, CallGates, FrontRuntime, MAX_ACTIVE_WORKERS, WorkerGuard};
use super::his_words::is_hold_phrase;
use super::outgoing::require_forward_room;
use super::projects::active_project_spoken_names;
use super::say::append_front_reply_or_dm;
use super::settings::FrontConfig;
use super::told_by_code::asks_for_overall_report;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::read_checked;
use fleetd_chat::store::{dm_room, ChatStore};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Spoken once after a server start when the owner's last sentence never got an answer.
pub(super) const RESTARTED_NOTICE: &str = "I was restarted; please say that again.";
/// The same, when his last sentence was posted to an agent before the stop.
pub(super) const RESTARTED_SENT_NOTICE: &str = "I was restarted, but your last request did go out.";
/// How long after a start, and how often, a sentence without an answer is looked for: the server before this one ends its
/// own turns in that time.
pub(super) const RESTART_LOOK_FOR: Duration = Duration::from_secs(180);
pub(super) const RESTART_LOOK_EVERY: Duration = Duration::from_secs(10);
/// Recency cap for `RESTARTED_NOTICE` so old calls from hours ago never fire on restart (30 min).
const RESTART_UNANSWERED_MAX_AGE_S: f64 = 1800.0;

/// Where the questions left out by the server before this one are watched from, and the guard that does it once per row.
pub(super) struct ResumePaths {
    pub(super) resumed: Arc<AtomicBool>,
    pub(super) resumed_ids: Arc<Mutex<HashSet<String>>>,
    pub(super) active: Arc<AtomicUsize>,
    pub(super) chat_dir: PathBuf,
    pub(super) state_root: PathBuf,
    pub(super) settings_root: PathBuf,
}

/// Item (7): after a console restart, resume watching any questions left OUT in the last 30 min
/// (and mark look-ups cut off by restart as Failed) without ever double-watching a `row_id`.
pub(super) fn resume_open_questions(at: &ResumePaths, rt: &FrontRuntime, owner_name: &str, cfg: &FrontConfig) {
    if !cfg.enabled() {
        return;
    }
    let mut sheet = CallSheetStore::open(&at.state_root);
    let (asked_here, lookups_here) = {
        let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        (call.asked_here_snapshot(), call.lookups_here_snapshot())
    };
    let open: Vec<_> = {
        let mut seen = at.resumed_ids.lock().unwrap_or_else(|e| e.into_inner());
        sheet
            .open_questions_excluding(&lookups_here)
            .into_iter()
            .filter(|q| !q.row_id.is_empty() && !asked_here.contains(&q.row_id) && seen.insert(q.row_id.clone()))
            .collect()
    };
    if open.is_empty() {
        return;
    }
    at.resumed.store(true, Ordering::SeqCst);
    // This server may have been made while the one before it still wrote the sheet: reload to pick up its open items.
    let (rules, earlier) = {
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        call.reload();
        (call.rules(), call.earlier_calls_text().to_owned())
    };
    let store = ChatStore::new(&at.chat_dir, &at.state_root).with_settings_root(&at.settings_root);
    let Ok(room) = require_forward_room(&store, &cfg.room) else {
        return;
    };
    let active_projects = active_project_spoken_names(&store, &cfg.lead);
    let system_prefix = LiveDigest::default().format_talk_system_prefix(&rules, cfg.tone, &earlier, &active_projects);
    for q in open {
        watch_question(at, rt, cfg, owner_name, &room, &system_prefix, q);
    }
}

/// Wait beside everything else for the answer to a question that is out, and read it to him. One the voice asked in the
/// lead's private lane is answered in the lead's own words.
pub(super) fn watch_question(at: &ResumePaths, rt: &FrontRuntime, cfg: &FrontConfig, owner_name: &str, room: &str, system_prefix: &str, q: OpenQuestion) {
    if at.active.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_WORKERS {
        at.active.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    let guard = WorkerGuard(Arc::clone(&at.active));
    let (chat_dir, state_root, settings_root) = (at.chat_dir.clone(), at.state_root.clone(), at.settings_root.clone());
    let (rt, cfg, owner, sys) = (rt.clone(), cfg.clone(), owner_name.to_owned(), system_prefix.to_owned());
    let whole = q.room.is_some() || asks_for_overall_report(&q.about);
    let style = q.line_seat.map_or(ReplyStyle::Ordinary { report: whole }, |seat| ReplyStyle::Line { seat, notice: None });
    let room = q.room.unwrap_or_else(|| room.to_owned());
    let _ = std::thread::Builder::new().name("voice-front-resume".into()).spawn(move || {
        let _guard = guard;
        let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&settings_root).with_gate(gate_of(&rt.calls, q.window.as_ref()));
        fleetd_infra::dutyio::fold("voice-front", || {
            let silent = deliver_room_reply_talk(&store, &room, &q.row_id, &owner, &q.about, q.item, 0, &sys, "", &cfg, &rt, style);
            say_unanswered(&store, &cfg, &rt, silent.into_iter().collect());
        });
    });
}

/// One look at what the server before this one left: always take up any open questions the sheet holds, and speak the
/// restart line if a sentence of his stands unanswered, so neither waits for him to speak again.
pub(super) fn look_after_restart(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, at: &ResumePaths, min_age_s: f64) -> bool {
    resume_open_questions(at, rt, "", cfg);
    notify_unanswered_after_restart(store, cfg, &rt.call, &rt.calls, min_age_s)
}

/// If the owner's last recent row in `dm-<voice_front_seat>` is older than `min_age_s` and has no answer of the front after
/// it (and was not an intentional `@quiet` or hold turn), speak one plain line so he does not sit in silence, without
/// re-running the turn or sending any order a second time. Rows of agents in that lane are neither. -> whether it spoke.
pub(super) fn notify_unanswered_after_restart(store: &ChatStore, cfg: &FrontConfig, call: &Mutex<CallSheetStore>, gates: &Arc<OnceLock<CallGates>>, min_age_s: f64) -> bool {
    let owners = fleetd_chat::needs_act::owner_names(&store.settings());
    let checked = read_checked(store, &dm_room(&cfg.seat));
    let word = |r: &Row, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let Some(last) = checked.refs().into_iter().rev().find(|r| {
        let from = word(r, "from");
        !truthy(r.get("ack"))
            && !truthy(r.get("react"))
            && !word(r, "text").is_empty()
            && (from.eq_ignore_ascii_case(&cfg.seat) || owners.iter().any(|o| o.eq_ignore_ascii_case(&from)))
    }) else {
        return false;
    };
    let last_id = word(last, "id");
    if word(last, "from").eq_ignore_ascii_case(&cfg.seat) || is_hold_phrase(&word(last, "text")) {
        return false;
    }
    let Some(ts_s) = fleetd_infra::time::parse_ts_epoch(&word(last, "ts")) else {
        return false;
    };
    let age_s = fleetd_infra::time::now_epoch() - ts_s;
    let mut call = call.lock().unwrap_or_else(|e| e.into_inner());
    // The server before this one may have written this sheet after this server started: reload before judging went_out/quiet.
    call.reload();
    if age_s < min_age_s || age_s > RESTART_UNANSWERED_MAX_AGE_S || call.is_turn_quiet_or_ended(&last_id) {
        return false;
    }
    // By phone, and its call is over: he hears nothing more of it.
    let by_phone = word(last, "origin") == fleetd_chat::needs_act::PHONE_ORIGIN;
    let gate = gate_of(gates, call.window_of(&last_id));
    if by_phone && gate.is_none() {
        return false;
    }
    let store = &store.clone().with_gate(gate);
    let notice = if call.went_out(&last_id) { RESTARTED_SENT_NOTICE } else { RESTARTED_NOTICE };
    let Ok(rid) = append_front_reply_or_dm(store, &cfg.seat, &last_id, notice) else {
        return false;
    };
    call.record_front_row(&rid, &last_id, notice);
    true
}
