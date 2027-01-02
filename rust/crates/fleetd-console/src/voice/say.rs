//! What she says becomes a row of the lane, and each turn a line of the ledger.

use super::front::FrontRuntime;
use super::heard::{CallKey, HisTurn};
use super::settings::FrontConfig;
use super::text::{clip_chars, single_line};
use fleetd_chat::post::{dm as chat_dm, reply as chat_reply, PostOptions};
use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::io::Write;
use std::time::Instant;

/// Plain failure line spoken when the quick model returns unuseable JSON or drops out without an order.
pub(super) const PLAIN_FAILURE_LINE: &str = "I lost my words for a moment, and nothing was sent. Say that again, please.";

/// One command the model called for, for the ledger and for the model.
pub(super) struct Ran {
    pub what: String,
    pub ms: u64,
    pub ok: bool,
    pub text: String,
    /// It stands with an agent now.
    pub sent: bool,
}

/// His words, and an answer to them that no model is asked for.
#[allow(clippy::too_many_arguments)]
pub(super) fn say_without_model(
    store: &ChatStore,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    his: &HisTurn,
    started: Instant,
    his_words: &str,
    said: &str,
    why: &str,
) {
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_owner_turn(&his.ask_id, his_words, his.via);
    match append_front_reply_or_dm(store, &cfg.seat, &his.ask_id, said, &call_mark(rt, &his.call)) {
        Ok(rid) => {
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_front_row(&rid, &his.ask_id, said);
            heard_card_read(rt, his, said, &rid);
        }
        Err(e) => eprintln!("fleetd-console: voice-front answer not written ({why}): {e}"),
    }
    let ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store, &his.ask_id, None, his_words, &cfg.seat, &[], Some(1.0), false, why, ms, ms, &[], said, "",
    );
}

/// Guard (1), Contract §8 & §0g: append one compact JSONL line per live triage routing decision to
/// `<global>/.state/voice-front-triage.jsonl` with `first_ms`, `look`, `style`, `answer`, and `cut_off`.
#[allow(clippy::too_many_arguments)]
pub(super) fn append_triage_ledger(
    store: &ChatStore,
    ask_id: &str,
    row_id: Option<&str>,
    utterance: &str,
    target_seat: &str,
    cc: &[String],
    confidence: Option<f64>,
    fallback: bool,
    reason: &str,
    latency_ms: u64,
    first_ms: u64,
    looks: &[Ran],
    answer: &str,
    cut_off: &str,
) {
    let state_dir = store.fleet_global().join(".state");
    if let Err(e) = std::fs::create_dir_all(&state_dir) {
        eprintln!("fleetd-console: voice-front triage ledger mkdir failed: {e}");
        return;
    }
    let ledger_path = state_dir.join("voice-front-triage.jsonl");
    let ts = UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_default();
    let look_json: Vec<Value> = looks
        .iter()
        .map(|l| json!({"what": l.what, "ms": l.ms, "ok": l.ok}))
        .collect();
    let entry = json!({
        "ts": ts,
        "ask_id": ask_id,
        "row_id": row_id,
        "ask_snippet": clip_chars(&single_line(utterance), 140),
        "target_seat": target_seat,
        "cc": cc,
        "confidence": confidence,
        "fallback": fallback,
        "reason": clip_chars(&single_line(reason), 140),
        "elapsed_ms": latency_ms,
        "first_ms": first_ms,
        "look": look_json,
        "style": "talk",
        "answer": clip_chars(&single_line(answer), 600),
        "cut_off": clip_chars(&single_line(cut_off), 1_200),
    });
    let mut line = entry.to_string();
    line.push('\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    match fleetd_infra::fs::open_no_follow(&ledger_path, &mut opts, true) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                eprintln!("fleetd-console: voice-front triage ledger write failed: {e}");
            }
        }
        Err(e) => eprintln!("fleetd-console: voice-front triage ledger open failed: {e}"),
    }
}

pub(super) fn call_mark(rt: &FrontRuntime, call: &CallKey) -> String {
    if call.name.is_empty() {
        return String::new();
    }
    let ended = rt.overheard.lock().unwrap_or_else(|e| e.into_inner()).ended(call);
    let latest = rt.call.lock().unwrap_or_else(|e| e.into_inner()).is_latest_call(call.window.as_deref(), &call.name);
    if ended || !latest {
        String::new()
    } else {
        call.name.clone()
    }
}

pub(super) fn append_front_say_id(store: &ChatStore, front_seat: &str, text: &str, call: &str) -> Result<String, String> {
    let opts = PostOptions { origin: Some("voice-front".into()), call: (!call.is_empty()).then(|| call.to_owned()), ..Default::default() };
    chat_dm(store, front_seat, front_seat, text, &opts)
        .map(|(_, row)| row.id.unwrap_or_default())
        .map_err(|e| e.to_string())
}

/// Write a streamed answer row tied to `ask_id` via `reply_to` (so cut-in in `console_voice.js`
/// targets THAT answer's `data-reply` while allowing look-up results and agent replies through).
pub(super) fn append_front_reply_or_dm(
    store: &ChatStore,
    front_seat: &str,
    ask_id: &str,
    text: &str,
    call: &str,
) -> Result<String, String> {
    let opts = PostOptions { origin: Some("voice-front".into()), call: (!call.is_empty()).then(|| call.to_owned()), ..Default::default() };
    if !ask_id.is_empty() {
        let lane = dm_room(front_seat);
        if let Ok(row) = chat_reply(store, &lane, front_seat, ask_id, text, &opts) {
            return Ok(row.id.unwrap_or_default());
        }
    }
    append_front_say_id(store, front_seat, text, call)
}

/// Append the front line tied to `ask_id` and record it on the call sheet: one thing written once,
/// for every site that speaks the front's own line. `true` when the row was written (and recorded).
pub(super) fn say_front(store: &ChatStore, cfg: &FrontConfig, his: &HisTurn, rt: &FrontRuntime, text: &str) -> bool {
    match append_front_reply_or_dm(store, &cfg.seat, &his.ask_id, text, &call_mark(rt, &his.call)) {
        Ok(rid) => {
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_front_row(&rid, &his.ask_id, text);
            heard_card_read(rt, his, text, &rid);
            true
        }
        Err(e) => {
            eprintln!("fleetd-console: voice-front answer not written: {e}");
            false
        }
    }
}

pub(super) fn heard_card_read(rt: &FrontRuntime, his: &HisTurn, spoken: &str, row_id: &str) {
    let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(read) = call.take_card_read_staged(&his.call, spoken) {
        call.await_card_read_heard(&read.id, read.rev, &read.call, row_id);
    }
}

/// `say_front`, and when the row was written: set `row1_ms` if none is set yet, and push `text` to
/// `spoken_log`. A failed append records nothing and leaves both alone.
#[allow(clippy::too_many_arguments)]
pub(super) fn say_front_spoken(
    store: &ChatStore,
    cfg: &FrontConfig,
    his: &HisTurn,
    rt: &FrontRuntime,
    started: Instant,
    row1_ms: &mut Option<u64>,
    spoken_log: &mut Vec<String>,
    text: &str,
) {
    if say_front(store, cfg, his, rt, text) {
        if row1_ms.is_none() {
            *row1_ms = Some(started.elapsed().as_millis() as u64);
        }
        spoken_log.push(text.to_owned());
    }
}
