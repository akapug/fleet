//! What a console takes up after a start: his last sentence without an answer, and questions that are still out.

use super::answers::watch;
use super::call_sheet::CallSheetStore;
use super::front::{gate_of, FrontRuntime};
use super::heard::{is_hold_phrase, CallKey};
use super::her_words::only_says_she_looks;
use super::outgoing::require_forward_room;
use super::say::{append_front_reply_or_dm, call_mark};
use super::settings::FrontConfig;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::read_checked_render;
use fleetd_chat::store::{dm_room, ChatStore};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    pub(super) chat_dir: PathBuf,
    pub(super) state_root: PathBuf,
    pub(super) settings_root: PathBuf,
}

/// Item (7): after a console restart, resume watching any questions left OUT in the last 30 min
/// without ever double-watching a `row_id`.
pub(super) fn resume_open_questions(at: &ResumePaths, rt: &FrontRuntime, owner_name: &str, cfg: &FrontConfig) {
    if !cfg.enabled() {
        return;
    }
    let asked_here = rt.call.lock().unwrap_or_else(|e| e.into_inner()).asked_here_snapshot();
    let open: Vec<_> = {
        let mut seen = at.resumed_ids.lock().unwrap_or_else(|e| e.into_inner());
        let open = CallSheetStore::open(&at.state_root).open_questions();
        open.into_iter().filter(|q| !q.row_id.is_empty() && !asked_here.contains(&q.row_id) && seen.insert(q.row_id.clone())).collect()
    };
    if open.is_empty() {
        return;
    }
    at.resumed.store(true, Ordering::SeqCst);
    // This server may have been made while the one before it still wrote the sheet: reload to pick up its open items.
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).reload();
    let store = ChatStore::new(&at.chat_dir, &at.state_root).with_settings_root(&at.settings_root);
    let Ok(room) = require_forward_room(&store, &cfg.room) else { return };
    for q in open {
        watch(&store.clone().with_gate(gate_of(&rt.calls, q.window.as_ref())), cfg, rt, owner_name, &room, q, None);
    }
}

/// One look at what the server before this one left: always take up any open questions the sheet holds, and speak the
/// restart line if a sentence of his stands unanswered, so neither waits for him to speak again.
pub(super) fn look_after_restart(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, at: &ResumePaths, min_age_s: f64) -> bool {
    resume_open_questions(at, rt, "", cfg);
    notify_unanswered_after_restart(store, cfg, rt, min_age_s)
}

/// If the owner's last recent row in `dm-<voice_front_seat>` is older than `min_age_s` and no answer of the front ended its
/// turn (and it was not an intentional `@quiet` or hold turn), speak one plain line so he does not sit in silence, without
/// re-running the turn or sending any order a second time. Rows of agents in that lane are neither. -> whether it spoke.
pub(super) fn notify_unanswered_after_restart(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, min_age_s: f64) -> bool {
    let (call, gates) = (&rt.call, &rt.calls);
    let owners = fleetd_chat::needs_act::owner_names(&store.settings());
    let checked = read_checked_render(store, &dm_room(&cfg.seat));
    let word = |r: &Row, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let rows = checked.refs();
    let Some(at) = rows.iter().rposition(|r| {
        !truthy(r.get("ack")) && !truthy(r.get("react")) && !word(r, "text").is_empty() && owners.iter().any(|o| o.eq_ignore_ascii_case(&word(r, "from")))
    }) else {
        return false;
    };
    let (last, last_id) = (rows[at], word(rows[at], "id"));
    // "Let me look." is no answer yet, and what she said to other words of his is none to these.
    let answers = |r: &Row| {
        word(r, "from").eq_ignore_ascii_case(&cfg.seat) && !only_says_she_looks(&word(r, "text")) && matches!(word(r, "reply_to").as_str(), to if to.is_empty() || to == last_id)
    };
    if rows[at + 1..].iter().any(|r| answers(r)) || is_hold_phrase(&word(last, "text")) {
        return false;
    }
    let Some(ts_s) = fleetd_infra::time::parse_ts_epoch(&word(last, "ts")) else {
        return false;
    };
    let age_s = fleetd_infra::time::now_epoch() - ts_s;
    let (window, name, went_out, gate) = {
        let mut call = call.lock().unwrap_or_else(|e| e.into_inner());
        // The server before this one may have written this sheet after this server started: reload before judging went_out/quiet.
        call.reload();
        if age_s < min_age_s || age_s > RESTART_UNANSWERED_MAX_AGE_S || call.is_turn_quiet_or_ended(&last_id) {
            return false;
        }
        // By phone, and its call is over: he hears nothing more of it.
        let by_phone = word(last, "origin") == fleetd_chat::needs_act::PHONE_ORIGIN;
        let window = call.window_of(&last_id).cloned();
        let gate = gate_of(gates, window.as_ref());
        if by_phone && gate.is_none() {
            return false;
        }
        (window, call.call_name_of(&last_id).cloned().unwrap_or_default(), call.went_out(&last_id), gate)
    };
    let call_key = CallKey::new(window.as_deref(), name.as_str());
    let store = &store.clone().with_gate(gate);
    let notice = if went_out { RESTARTED_SENT_NOTICE } else { RESTARTED_NOTICE };
    // call_mark takes the sheet's lock itself, so it is read with the guard dropped.
    let mark = call_mark(rt, &call_key);
    let Ok(rid) = append_front_reply_or_dm(store, &cfg.seat, &last_id, notice, &mark) else {
        return false;
    };
    call.lock().unwrap_or_else(|e| e.into_inner()).record_front_row(&rid, &last_id, notice);
    true
}
