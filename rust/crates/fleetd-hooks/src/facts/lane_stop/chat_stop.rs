//! Stop-guard context, helper nag, chat inbox, and chat beacon readers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Map, Value};

use crate::facts::seat::resolved_seat;
use crate::facts::{read_json_opt, LiveFactContext};

fn session_seat_in_roster(rows: &Map<String, Value>, sid: &str) -> Option<String> {
    let mut current: Option<&str> = None;
    let mut history: Option<&str> = None;
    for (name, val) in rows {
        let Some(row) = val.as_object() else { continue };
        if row.get("session").and_then(Value::as_str) == Some(sid) {
            if current.is_none_or(|best| name.as_str() < best) {
                current = Some(name.as_str());
            }
        } else if current.is_none()
            && row
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(sid)))
            && history.is_none_or(|best| name.as_str() < best)
        {
            history = Some(name.as_str());
        }
    }
    current.or(history).map(str::to_string)
}

pub(super) fn read_stop_context(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let last = ctx.payload.get("last_assistant_message").and_then(Value::as_str).map(str::to_string);
    let active = ctx.payload.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false);
    let store = stop_store(ctx);
    let mut roster_cache: Option<(Arc<Map<String, Value>>, bool)> = None;
    let seat = if let Some(named) = ctx.scalars.seat.as_deref().filter(|s| !s.is_empty()) {
        Some(named.to_string())
    } else if let Some(sid) = ctx.session_id() {
        let (rows, failed) = roster_cache.get_or_insert_with(|| fleetd_chat::roster::roster_checked_shared(&store));
        if *failed {
            resolved_seat(ctx)
        } else {
            session_seat_in_roster(rows, sid).or_else(|| {
                crate::facts::seat::seat_of(None, &ctx.environ, None, &ctx.state_root, &ctx.chat_dir(), &ctx.global_dir, ctx.front_state_root()).or_else(|| {
                    crate::facts::seat::session_record_seat(&ctx.state_root, sid).map(|frozen| crate::facts::seat::current_name(&ctx.global_dir, ctx.front_state_root(), frozen))
                })
            })
        }
    } else {
        resolved_seat(ctx)
    };
    let seat = match (seat, ctx.session_id()) {
        (Some(s), Some(sid)) if !s.ends_with(fleetd_seats::foldswitch::KEEPER_SUFFIX) => {
            Some(fleetd_seats::foldswitch::as_keeper(&ctx.global_dir, &s, sid))
        }
        (s, _) => s,
    };
    let keeping = seat.as_deref().is_some_and(|s| s.ends_with(fleetd_seats::foldswitch::KEEPER_SUFFIX));
    let nested_run = !keeping && seat.as_deref().is_some_and(|s| nested_run(ctx, s));
    let room = stop_room(ctx);
    let mut guard = |key: &str| {
        seat.as_deref()
            .is_some_and(|s| guard_enabled_cached(ctx, &store, &mut roster_cache, key, s))
    };
    let (inbox_enabled, beacon_enabled) = (guard("stop_guard.inbox"), guard("stop_guard.beacon"));
    let daemon_home = ctx.environ.get("HOME").map(String::as_str);
    let session = ctx.session_id();
    let (unseated_taught, inbox_taught, beacon_taught) = match session {
        Some(sid) if !sid.is_empty() => (
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "stop-unseated"),
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "inbox"),
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "beacon"),
        ),
        _ => (false, false, false),
    };
    let stop_line_chars = crate::hooktext::stop_line_chars(&ctx.settings);
    let helper_nag = match (seat.as_deref(), keeping) {
        (Some(s), false) if !ctx.payload.get("agent_id").is_some_and(crate::facts::truthy) => {
            helper_nag_for_stop(ctx, s, session)
        }
        _ => None,
    };
    if let Some(rec) = ctx.stop_reads.as_deref().filter(|_| !active) {
        rec.word("seat", seat.as_deref());
        if seat.is_some() {
            rec.flag("rest", false);
            rec.word("session", session);
            rec.word("room", Some(room.as_str()));
            rec.flag("stop_guard.inbox", inbox_enabled);
            rec.flag("stop_guard.beacon", beacon_enabled);
            rec.flag("reply", false);
        } else {
            rec.flag("taught.stop-unseated", unseated_taught);
        }
    }
    Ok(json!({
        "stop_hook_active": active,
        "seat": seat, "session": session, "keeping": keeping, "nested_run": nested_run,
        "inbox_enabled": inbox_enabled, "beacon_enabled": beacon_enabled,
        "unseated_taught": unseated_taught, "inbox_taught": inbox_taught, "beacon_taught": beacon_taught,
        "stop_line_chars": stop_line_chars,
        "helper_nag": helper_nag,
        "has_last_assistant_message": last.is_some(), "last_assistant_message": last,
    }))
}

pub(super) fn read_stop_turn_owner(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    use crate::settle::owner_provenance::{StopTurn, StopTurnProvenance};
    let admit_midturn = ctx
        .settings
        .get("away.midturn_owner_present")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let turn = StopTurn::read(&ctx.payload, &ctx.settings);
    Ok(match turn {
        Some(turn) => match turn.provenance(&ctx.global_dir, &ctx.settings, admit_midturn) {
            StopTurnProvenance::Owner => json!(true),
            StopTurnProvenance::Machine => json!(false),
            StopTurnProvenance::Unknown => Value::Null,
        },
        None => Value::Null,
    })
}

fn read_declared_helpers(ctx: &LiveFactContext, seat: &str) -> Vec<Map<String, Value>> {
    if !fleetd_seats::record::valid_name(seat) {
        return Vec::new();
    }
    let rec = read_json_opt(&ctx.front_state_root().join("seats").join(format!("{seat}.json")))
        .ok()
        .flatten();
    let Some(items) = rec.as_ref().and_then(|d| d.get("helpers")).and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .filter(|h| {
            h.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| !n.is_empty() && !n.contains('/') && !n.contains(".."))
        })
        .cloned()
        .collect()
}

fn read_helper_state(global_dir: &Path, seat: &str, name: &str) -> Option<Value> {
    read_json_opt(&global_dir.join(".state").join("helpers").join(format!("{seat}.{name}.json")))
        .ok()
        .flatten()
}

fn read_helper_nag_count(global_dir: &Path, seat: &str, session: Option<&str>) -> i64 {
    let Some(sid) = session.filter(|s| !s.is_empty()) else {
        return 0;
    };
    read_json_opt(&global_dir.join(".state").join("helpers").join(format!("{seat}.nag.json")))
        .ok()
        .flatten()
        .and_then(|d| d.get(sid).and_then(Value::as_i64))
        .unwrap_or(0)
        .max(0)
}

fn helper_nag_for_stop(ctx: &LiveFactContext, seat: &str, session: Option<&str>) -> Option<Value> {
    let declared = read_declared_helpers(ctx, seat);
    if declared.is_empty() {
        return None;
    }
    let stale = ctx
        .settings
        .get("helpers.beat_stale_s")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(60.0, 86_400.0))
        .unwrap_or(900.0);
    let now = ctx.now_epoch;
    let session_opt = session.filter(|s| !s.is_empty());
    let mut missing = Vec::new();
    for h in declared {
        let Some(hname) = h.get("name").and_then(Value::as_str) else { continue };
        let hdoc = read_helper_state(&ctx.global_dir, seat, hname);
        let owner = hdoc
            .as_ref()
            .and_then(|d| d.get("owner_session"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let beat = hdoc
            .as_ref()
            .and_then(|d| d.get("beat"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let alive = owner.is_some_and(|o| {
            (now - beat) < stale && fleetd_seats::foldswitch::keeper_of(&ctx.global_dir, seat, o).is_none()
        });
        if (!alive && owner != session_opt) || (owner == session_opt && (now - beat) >= stale) {
            missing.push(h);
        }
    }
    if missing.is_empty() {
        return None;
    }
    let nag_max = ctx
        .settings
        .get("helpers.start_nag_max")
        .and_then(Value::as_i64)
        .map(|n| n.clamp(0, 20))
        .unwrap_or(2);
    let count = read_helper_nag_count(&ctx.global_dir, seat, session_opt);
    if count >= nag_max {
        return None;
    }
    let model_default = ctx
        .settings
        .get("helpers.model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("opus");
    let mut lines = Vec::with_capacity(missing.len() + 2);
    lines.push(format!(
        "[fleet helper] seat {seat} declares {} standing the helper that runs nowhere now; start {} before you end this turn:",
        missing.len(),
        if missing.len() == 1 { "it" } else { "each" }
    ));
    for h in &missing {
        let hname = h.get("name").and_then(Value::as_str).unwrap_or("");
        let hmodel = h
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_default);
        let desc_json = serde_json::to_string(&format!("{hname} for {seat}")).unwrap_or_else(|_| format!("\"{hname} for {seat}\""));
        let model_json = serde_json::to_string(hmodel).unwrap_or_else(|_| format!("\"{hmodel}\""));
        lines.push(format!(
            "  Agent(description={desc_json}, subagent_type=\"general-purpose\", model={model_json}, run_in_background=true, prompt=<the text `fleet seat helper brief {seat} {hname}` prints>)"
        ));
    }
    lines.push(format!(
        "  (said at most {nag_max} times a session; `fleet seat helper status {seat} <name>` shows its owner)"
    ));
    Some(json!({
        "hold": lines.join("\n"),
        "seat": seat,
        "session": session_opt,
        "count": count.saturating_add(1),
    }))
}

fn stop_ok() -> Value { json!({ "status": "ok", "hold": null, "reason": null }) }
fn stop_not_moved(reason: &str) -> Value { json!({ "status": "not_moved", "hold": null, "reason": reason }) }

/// Seconds a watch-arming Monitor gets before the Stop beacon hold fires (prior default `beacons.arm_grace_s`).
const ARM_GRACE_S: f64 = 60.0;

/// The grace a Monitor that arms the seat's watch gets before the Stop's beacon hold speaks.
fn arm_grace_s(_ctx: &LiveFactContext) -> f64 {
    ARM_GRACE_S
}

/// When this session's newest Monitor that arms a watch ran (`settle::committed`'s `watch-at` in the session's
/// `counters.json`), or None when none ran. A watch is armed a moment after its Monitor call, so a Stop inside the
/// grace owes no hold; a Stop past it holds as before.
fn watch_started(ctx: &LiveFactContext) -> Option<f64> {
    let sid = ctx.session_id()?;
    let path = crate::settle::session_dir(&ctx.global_dir, sid).join("counters.json");
    let at = match crate::settle::read_counters(&path)?.get("watch-at") {
        Some(fleetd_infra::pyjson::PyJson::Float(f)) => *f,
        _ => return None,
    };
    (at.is_finite() && at > 0.0 && at <= ctx.now_epoch).then_some(at)
}
pub(super) fn sanitize_segment(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect()
}

pub(super) fn read_chat_inbox(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    read_chat_inbox_with(ctx, &fleetd_seats::census::RealProc::default())
}

/// [`read_chat_inbox`] over the process table `proc` its live-waiter read walks.
pub fn read_chat_inbox_with(ctx: &LiveFactContext, proc: &dyn fleetd_seats::census::ProcFs) -> Result<Value, String> {
    let Some(seat) = resolved_seat(ctx) else { return Ok(stop_ok()) };
    let rec = ctx.stop_reads.as_deref();
    let store = stop_store(ctx);
    let primary = stop_room(ctx);
    let session = ctx.session_id();
    let read = fleetd_chat::stopread::pending(&store, &seat, session, &primary);
    let restarting = fleetd_chat::look::restarting(&store, &seat)
        || fleetd_seats::helperdoor::pauses(&ctx.front_state_root().join("seats"), &seat);
    let rows: Vec<(String, Map<String, Value>)> = if restarting {
        let chat_settings = fleetd_chat::settings::Settings::new(store.settings_root());
        read.rows
            .into_iter()
            .filter(|(_, row)| {
                fleetd_chat::needs_act::owner_message(row, &chat_settings)
                    || fleetd_chat::look::direct_order(&store, &chat_settings, &seat, row, ctx.now_epoch)
            })
            .collect()
    } else {
        read.rows
    };
    if let Some(rec) = rec {
        rec.rows("pending", &rows);
        if !read.unread.is_empty() {
            rec.raw("unread", json!(read.unread));
        }
    }
    let latch = fleetd_chat::stopread::latch_path(&store, &primary, &seat, session, fleetd_chat::stopread::INBOX_LATCH);
    let told = fleetd_chat::stopread::told(&store, &primary, &seat, session);
    let fault_id = (!read.unread.is_empty()).then(|| format!("unread:{}", &sha256_hex(read.unread.join("\n").as_bytes())[..12]));
    if rows.is_empty() && fault_id.is_none() {
        if told.as_ref().is_some_and(|t| !t.is_empty()) {
            return Ok(json!({ "status": "ok", "hold": null, "reason": null, "latch": inbox_latch_args(&latch, &[], &seat, session, &BTreeMap::new()) }));
        }
        return Ok(stop_ok());
    }
    if let Some(rec) = rec {
        rec.ids("told", told.as_deref());
    }
    let said: BTreeSet<String> = told.iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let rid = |row: &Map<String, Value>| row.get("id").map_or_else(|| "None".to_string(), fleetd_chat::render::py_str);
    let mut ids: Vec<String> = rows.iter().map(|(room, row)| format!("{room}:{}", rid(row))).chain(fault_id.clone()).collect();
    ids.sort();
    if ids.iter().all(|id| said.contains(id)) {
        return Ok(stop_ok());
    }
    let now = ctx.now_epoch;
    let live = read.unread.is_empty() && !rows.is_empty() && {
        let register = fleetd_seats::record::Register::new(ctx.front_state_root().join("seats"), ctx.global_dir.join("seats"))
            .with_global_dir(ctx.global_dir.clone());
        live_waiter(ctx, proc, &seat, &register).ok().flatten().is_some()
    };
    if let Some(rec) = rec {
        rec.raw("now", json!(now));
        rec.flag("waiter", live);
    }
    if live && beacon_covers(ctx, &store, &rows, &seat, now) {
        return Ok(stop_ok());
    }
    // Rows that only just came are named and the turn ends: none is latched or crossed, so each still wakes the
    // waiter, holds a later Stop once it is older than the bound, and, for a seat with no waiter, is the beacon
    // check's and the deaf-seat wake's (fleetd-chat deafwake.rs). The hold stays for what it was made for: rows that
    // sat unread past the bound.
    if read.unread.is_empty() && all_young(ctx, &rows, now) {
        let ids: Vec<String> = rows.iter().take(3).map(|(_, row)| rid(row).chars().take(8).collect()).collect();
        let more = if rows.len() > ids.len() { format!(" and {} more", rows.len() - ids.len()) } else { String::new() };
        return Ok(json!({ "status": "ok", "hold": null, "reason": null,
            "young": format!("[fleet stop-guard] {} new for you ({}{more}): `fleet chat read` when you next work.", rows.len(), ids.join(" ")) }));
    }
    if let Some(rec) = rec {
        rec.holding("inbox");
    }
    const STOP_GUARD_ROW_CHARS: usize = 160;
    const STOP_GUARD_MAX_ROWS: usize = 3;
    let (most, width) = (STOP_GUARD_MAX_ROWS, STOP_GUARD_ROW_CHARS);
    let mut lines = Vec::new();
    let mut whole: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (room, row) in rows.iter().take(most) {
        let (line, shown) = inbox_row_line(room, row, now, width);
        if shown {
            whole.entry(room.clone()).or_default().insert(rid(row));
        }
        lines.push(format!("   {line}"));
    }
    let short = |row: &Map<String, Value>| rid(row).chars().take(8).collect::<String>();
    let mut hold = String::new();
    if !rows.is_empty() {
        let shown: Vec<String> = rows.iter().take(most).map(|(_, r)| short(r)).collect();
        let rest: Vec<String> = rows.iter().skip(most).map(|(_, r)| short(r)).collect();
        let more = if rest.is_empty() { String::new() } else { format!("; +{} more: `fleet chat read --id {}`", rest.len(), rest.join(",")) };
        hold = format!("Unread for you ({}) -> act on {}, or `fleet chat ack {}`{more}\n{}",
            rows.len(), if rows.len() == 1 { "it" } else { "each" }, shown.join(" "), lines.join("\n"));
    }
    if !read.unread.is_empty() {
        if !hold.is_empty() {
            hold.push('\n');
        }
        hold.push_str(&format!("Unread state UNKNOWN: {} did not read, so rows to you may be waiting there: `fleet chat read --dm --seat {seat}` and `fleet chat read --caught-up`", read.unread.join("; ")));
    }
    Ok(json!({ "status": "ok", "hold": hold, "reason": null, "latch": inbox_latch_args(&latch, &ids, &seat, session, &whole) }))
}

/// Whether every one of `rows` is younger than `seats.inbox_note_max_age_s`; a stamp or a bound that does not read is not.
fn all_young(ctx: &LiveFactContext, rows: &[(String, Map<String, Value>)], now: f64) -> bool {
    let Some(bound) = ctx.settings.get("seats.inbox_note_max_age_s").and_then(Value::as_f64) else { return false };
    !rows.is_empty() && rows.iter().all(|(_, row)| {
        row.get("ts").and_then(Value::as_str).and_then(fleetd_chat::readop::parse_ts_epoch).is_some_and(|at| now - (at as f64) < bound)
    })
}

fn beacon_covers(ctx: &LiveFactContext, store: &fleetd_chat::store::ChatStore, rows: &[(String, Map<String, Value>)], seat: &str, now: f64) -> bool {
    let Some(bound) = ctx.settings.get("seats.inbox_note_max_age_s").and_then(Value::as_f64) else { return false };
    let scope = fleetd_chat::deliverable::seat_scope(store, seat, now as i64);
    let chat_settings = fleetd_chat::settings::Settings::new(&ctx.global_dir);
    !rows.is_empty() && rows.iter().all(|(room, row)| {
        let at = row.get("ts").and_then(Value::as_str).and_then(fleetd_chat::readop::parse_ts_epoch);
        at.is_some_and(|at| now - (at as f64) < bound)
            && fleetd_chat::deliverable::deliverable(&chat_settings, row, seat, room, &scope, false, true)
    })
}

fn inbox_row_line(room: &str, row: &Map<String, Value>, now: f64, width: usize) -> (String, bool) {
    let text = row.get("text").or_else(|| row.get("message")).and_then(Value::as_str).unwrap_or("");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let id8: String = row.get("id").and_then(Value::as_str).unwrap_or("UNKNOWN").chars().take(8).collect();
    let whole = flat.chars().count() <= width;
    let snippet = if whole { flat.clone() } else { format!("{} … [cut: fleet chat read --id {id8} --full]", flat.chars().take(width).collect::<String>()) };
    let age = row.get("ts").and_then(Value::as_str).and_then(fleetd_chat::readop::parse_ts_epoch).map(|at| at as f64)
        .filter(|at| *at <= now).map_or_else(String::new, |at| format!(" ({}m)", ((now - at) / 60.0) as i64));
    let room_part = if room == "main" { String::new() } else { format!(" #{room}") };
    let sender = row.get("sender").or_else(|| row.get("from")).and_then(Value::as_str).unwrap_or("unknown");
    (format!("{id8}{age}{room_part} {sender}: \"{snippet}\""), whole)
}

fn inbox_latch_args(latch: &Path, ids: &[String], seat: &str, session: Option<&str>, whole: &BTreeMap<String, BTreeSet<String>>) -> Value {
    json!({ "path": latch.display().to_string(), "ids": ids, "seat": seat, "session": session, "whole": whole })
}

/// The chat store a Stop's guard reads.
fn stop_store(ctx: &LiveFactContext) -> fleetd_chat::store::ChatStore {
    fleetd_chat::store::ChatStore::new(ctx.chat_dir(), ctx.global_dir.clone())
}

fn stop_room(ctx: &LiveFactContext) -> String {
    let env = |k: &str| ctx.environ.get(k).map(String::as_str).filter(|s| !s.is_empty());
    if let Some(room) = env("FLEET_CHAT_ROOM").or_else(|| env("MELD_CHAT_ROOM")) {
        return room.to_string();
    }
    let cwd = ctx.payload.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| env("PWD"));
    cwd.and_then(|c| fleetd_chat::readop::room_of(&ctx.global_dir, c)).unwrap_or_else(|| "main".to_string())
}

fn guard_enabled_cached(
    ctx: &LiveFactContext,
    store: &fleetd_chat::store::ChatStore,
    roster: &mut Option<(Arc<Map<String, Value>>, bool)>,
    key: &str,
    seat: &str,
) -> bool {
    let host = ctx.settings.get(key).and_then(Value::as_bool).unwrap_or(true);
    let Some(canonical) = fleetd_chat::names::canonical(seat) else { return host };
    let list = match key {
        "stop_guard.inbox" => "stop_guard.inbox_seats",
        "stop_guard.beacon" => "stop_guard.beacon_seats",
        _ => return host,
    };
    let words: Vec<&str> = ctx.settings.get(list).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if words.is_empty() {
        return host;
    }
    let (rows, failed) = roster.get_or_insert_with(|| fleetd_chat::roster::roster_checked_shared(store));
    let hits = rows.keys().filter(|n| fleetd_chat::names::canonical(n).as_deref() == Some(canonical.as_str())).count();
    if *failed || hits != 1 {
        return host;
    }
    let mut value = None;
    for word in words {
        if let Some((name, cand)) = word.split_once('=') {
            if fleetd_chat::names::recipient_matches(name, &canonical) {
                value = Some(cand);
            }
        }
    }
    match value {
        Some("on") => true,
        Some("off") => false,
        _ => host,
    }
}

pub const BEACON_LATCH: &str = "stopbeacon";

fn live_waiter(
    ctx: &LiveFactContext,
    proc: &dyn fleetd_seats::census::ProcFs,
    seat: &str,
    register: &fleetd_seats::record::Register,
) -> std::io::Result<Option<(i32, u64)>> {
    let proc_root = proc.root_hint().unwrap_or(&ctx.state_root);
    let memo_key = (proc_root.to_path_buf(), seat.to_ascii_lowercase());
    let cached = ctx
        .waiter_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&memo_key)
        .cloned();
    if let Some(hit) = cached {
        match hit {
            Ok(Some((pid, start))) => {
                if matches!(proc.stat(pid), Ok(Some(s)) if s.starttime == start) {
                    return Ok(Some((pid, start)));
                }
                ctx.waiter_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&memo_key);
            }
            Ok(None) => return Ok(None),
            Err((kind, msg)) => return Err(std::io::Error::new(kind, msg)),
        }
    }
    let chat_settings = fleetd_chat::settings::Settings::new(&ctx.global_dir);
    let standing_pids = fleetd_chat::beacons::registered_waits(
        &fleetd_chat::beacons::registry_dir(&ctx.global_dir),
        seat,
        ctx.now_epoch,
        proc_root,
        &chat_settings,
    );
    let hint_pids: Vec<(i32, u64)> = standing_pids
        .iter()
        .filter_map(|&(pid, start)| Some((i32::try_from(pid).ok()?, start?)))
        .collect();
    let res = fleetd_seats::census::seat_waiter_with_hints(proc, proc_root, Some(&ctx.global_dir), seat, &hint_pids, std::time::Duration::ZERO, || register.walk_options());
    let stored = match &res {
        Ok(v) => Ok(*v),
        Err(e) => Err((e.kind(), e.to_string())),
    };
    ctx.waiter_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(memo_key, stored);
    res
}

pub(super) fn read_chat_beacon(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    read_chat_beacon_with(ctx, &fleetd_seats::census::RealProc::default())
}

pub fn read_chat_beacon_with(ctx: &LiveFactContext, proc: &dyn fleetd_seats::census::ProcFs) -> Result<Value, String> {
    let Some(seat) = resolved_seat(ctx) else { return Ok(stop_ok()) };
    let rec = ctx.stop_reads.as_deref();
    let stamped = crate::facts::seat::chat_name(&ctx.environ, &ctx.global_dir, ctx.front_state_root());
    if let Some(rec) = rec { rec.word("stamped", stamped.as_deref()); }
    let Some(stamped) = stamped.filter(|s| !s.is_empty() && s.eq_ignore_ascii_case(&seat)) else { return Ok(stop_ok()) };
    let store = stop_store(ctx);
    let (roster, roster_failed) = fleetd_chat::roster::roster_checked_shared(&store);
    if roster_failed { return Ok(stop_not_moved("stop.beacon_roster_unreadable")); }
    let rostered = fleetd_chat::roster::seat_row(&seat, &roster).is_some();
    if let Some(rec) = rec { rec.flag("rostered", rostered); }
    if !rostered { return Ok(stop_ok()); }
    let register = fleetd_seats::record::Register::new(ctx.front_state_root().join("seats"), ctx.global_dir.join("seats")).with_global_dir(ctx.global_dir.clone());
    let own_val = fleetd_seats::record::valid_name(&seat)
        .then(|| crate::facts::seat::read_json_cached(&ctx.front_state_root().join("seats").join(format!("{seat}.json"))).ok().flatten())
        .flatten();
    let fallback_map;
    let record = match own_val.as_deref().and_then(Value::as_object) {
        Some(obj) => Some(obj),
        None => {
            fallback_map = register.get_map(&seat).ok().flatten();
            fallback_map.as_ref()
        }
    };
    let pane = record.is_some_and(|r| {
        r.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(r)))
    });
    if let Some(rec) = rec { rec.flag("pane", pane); }
    if pane { return Ok(stop_ok()); }
    let latch = fleetd_chat::stopread::latch_path(&store, &stop_room(ctx), &seat, ctx.session_id(), BEACON_LATCH);
    let arm = PathBuf::from(format!("{}.arm", latch.display()));
    let word = |p: &Path| read_regular(p).ok().map(|b| String::from_utf8_lossy(&b).trim().to_string());
    let (last, last_epoch) = (word(&latch), word(&arm));
    if let Some(held) = fleetd_chat::look::rest_holds_waits(&store, &seat, ctx.now_epoch) {
        if let Some(rec) = rec { rec.word("beacon.rest", Some(&held)); }
        let epoch = last_epoch.clone().unwrap_or_else(|| "0".into());
        if last.as_deref() == Some("resting") {
            return Ok(stop_ok());
        }
        return Ok(json!({
            "status": "ok", "hold": null, "reason": null,
            "rest": format!("{seat} is {held}: its waiter does not re-arm while it rests, so this Stop owes no beacon; the rest's end owes it again."),
            "latch": { "path": latch.display().to_string(), "state": "resting", "epoch": epoch },
        }));
    }
    let Ok(waiter) = live_waiter(ctx, proc, &stamped, &register) else {
        return Ok(stop_not_moved("stop.beacon_proc_unreadable"));
    };
    if waiter.is_none() && watch_started(ctx).is_some_and(|at| ctx.now_epoch - at <= arm_grace_s(ctx)) {
        return Ok(stop_ok());
    }
    let newest = waiter.is_none().then(|| newest_arm(&ctx.global_dir, &seat)).flatten();
    let (state, epoch) = match waiter {
        Some((pid, start)) => ("armed", format!("{pid}:{start}")),
        None => ("missing-idle", newest.as_ref().map(|n| n.epoch.clone()).or(last_epoch.clone()).unwrap_or_else(|| "0".into())),
    };
    if let Some(rec) = rec {
        rec.word("beacon.last", last.as_deref());
        rec.word("beacon.last_epoch", last_epoch.as_deref());
        rec.flag("beacon.waiter", waiter.is_some());
        rec.word("beacon.epoch", Some(&epoch));
    }
    let same = last.as_deref() == Some(state) && last_epoch.as_deref() == Some(epoch.as_str());
    let latch_args = (!same).then(|| json!({ "path": latch.display().to_string(), "state": state, "epoch": epoch }));
    if state == "armed" || same {
        return Ok(match latch_args {
            Some(args) => json!({ "status": "ok", "hold": null, "reason": null, "latch": args }),
            None => stop_ok(),
        });
    }
    if let Some(rec) = rec { rec.holding("beacon"); }
    let ended = newest.filter(|n| n.epoch == epoch).and_then(|n| n.ended.map(|how| (n.pid, how)));
    let gone = ended.map_or_else(String::new, |(pid, how)| {
        let which = pid.map_or_else(|| "no proved pid".to_string(), |p| format!("pid {p}"));
        format!(". The last one ({which}) already exited ({how}): a wait returns at once while a row waits for you, so arm a fresh one after reading")
    });
    let names = record.map(fleetd_seats::recipe::arm_names).unwrap_or_default();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let arm = fleetd_seats::wake::waiters::beacon_arm(&names, &stamped, &|k| ctx.settings.get(k).cloned());
    let quiet_bg = arm
        .warm
        .then(|| {
            crate::settle::owner_provenance::StopTurn::read(&ctx.payload, &ctx.settings)
                .and_then(|turn| turn.prompt())
                .and_then(|prompt| crate::settle::prompt::beacon_timeout_rows(&prompt))
                .and_then(|rows| arm.quiet_command(rows))
        })
        .flatten();
    let hold = if let Some(cmd) = quiet_bg {
        format!(
            "No beacon armed: quiet Monitor timeout — run in background `{cmd}` (Bash with run_in_background: true; in a REPL, `.timeout(3000)`), not the Monitor. It waits with no timeout until a row comes{gone}"
        )
    } else if arm.warm {
        format!("No beacon armed: arm one: {}{gone}", arm.first())
    } else {
        format!("No beacon armed: run in background `{}`. It stays up through your working turns and exits only to wake you idle, so arm it once per wake{gone}", arm.command)
    };
    let mut out = json!({
        "status": "ok",
        "hold": hold,
        "reason": null,
    });
    if let Some(args) = latch_args { out["latch"] = args; }
    Ok(out)
}

/// The seat's newest arm by its `armed` stamp: a registry row (`<global>/.state/beacons/<key>.<pid>.json`) or the
/// seat's unproven record (`<key>.unproven.json`).
struct Arm {
    /// `<pid>:<starttime>` (`unproven:<armed>` for the unproven record), the beacon latch's epoch.
    epoch: String,
    /// The waiting process, None for an unproven arm the front named no pid for.
    pid: Option<u64>,
    /// The row's `ended_how` once its wait has ended (`once`: it rang), else None.
    ended: Option<String>,
}

/// The record's `ended_how` once its wait has ended, else None.
fn ended_how(row: &Value) -> Option<String> {
    row.get("ended").is_some_and(|v| !v.is_null()).then(|| {
        row.get("ended_how").and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or("ended").to_string()
    })
}

fn newest_arm(global_dir: &Path, seat: &str) -> Option<Arm> {
    let dir = fleetd_chat::beacons::registry_dir(global_dir);
    let key = fleetd_chat::beacons::registry_key(seat);
    let mut best: Option<(f64, Arm)> = None;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((stem, pid)) = fleetd_chat::beacons::row_name(&name) else { continue };
        if stem != key {
            continue;
        }
        let Some(row) = read_json_opt(&dir.join(&name)).ok().flatten() else { continue };
        let at = row.get("armed").and_then(Value::as_f64).unwrap_or(0.0);
        let start = row.get("starttime").and_then(Value::as_u64).map_or_else(String::new, |s| s.to_string());
        if best.as_ref().is_none_or(|(b, _)| at > *b) {
            best = Some((at, Arm { epoch: format!("{pid}:{start}"), pid: Some(pid), ended: ended_how(&row) }));
        }
    }
    // A wait armed with no proved process is the seat's unproven record, not a row: still an arm, so the latch moves on
    // it (epoch `unproven:<armed>`), and it is never read as a live waiter (that is `seat_waiter`'s /proc scan alone).
    if let Some(row) = read_json_opt(&fleetd_chat::beacons::unproven_path(global_dir, seat)).ok().flatten() {
        let at = row.get("armed").and_then(Value::as_f64).unwrap_or(0.0);
        if best.as_ref().is_none_or(|(b, _)| at > *b) {
            best = Some((at, Arm { epoch: format!("unproven:{at}"), pid: row.get("pid").and_then(Value::as_u64), ended: ended_how(&row) }));
        }
    }
    best.map(|(_, arm)| arm)
}

/// Whether this Stop is a run the seat started inside its own session, not the seat's enrolled session: an `agy
/// --print` helper inherits FLEET_CHAT_NAME, so it was held for the seat's beacon and the seat's rows. Four facts
/// say so together: the Stop's session is not the one the seat's record holds; the record's session process is
/// alive under the start it was recorded with; and the nearest process above this hook that runs the same program
/// as that session is another process. A fold, a `/clear` or a resume keeps the recorded process or ends it, so a
/// seat whose record lags its new session still owes its waiter; a record or a tree that does not read says no.
fn nested_run(ctx: &LiveFactContext, seat: &str) -> bool {
    if !fleetd_seats::record::valid_name(seat) {
        return false;
    }
    let Some(record) = crate::facts::seat::read_json_cached(&ctx.front_state_root().join("seats").join(format!("{seat}.json"))).ok().flatten() else {
        return false;
    };
    let text = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(sid), Some(enrolled)) = (ctx.session_id(), text("session")) else { return false };
    let Some(pid) = record.get("session_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { return false };
    let born = fleetd_infra::proc::process_starttime(pid).map(|at| format!("proc:{at}"));
    if sid == enrolled || born.is_none() || born.as_deref() != text("session_pid_identity") {
        return false;
    }
    let Some((program, _)) = fleetd_infra::proc::process_comm_and_ppid(pid) else { return false };
    runs_under_another(ctx.caller_pid.and_then(|p| u32::try_from(p).ok()), pid, &program, fleetd_infra::proc::process_comm_and_ppid)
}

/// Whether the nearest process from `from` up that runs `program` is one other than `session`. No such process, or a tree
/// that stops reading first: false.
pub(super) fn runs_under_another(from: Option<u32>, session: u32, program: &str, parent: impl Fn(u32) -> Option<(String, u32)>) -> bool {
    let mut at = from.unwrap_or(0);
    for _ in 0..NESTED_LINEAGE_MAX {
        if at <= 1 {
            return false;
        }
        let Some((comm, up)) = parent(at) else { return false };
        if at == session || comm == program {
            return at != session;
        }
        at = up;
    }
    false
}

/// How far up `nested_run` reads: a hook runs a few shells under its own harness.
const NESTED_LINEAGE_MAX: usize = 16;
