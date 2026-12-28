//! Seat, session, compaction, directives, interrupts, beacon, clock, mood,
//! owed-asks, chat-delivery and per-session state fact readers (said-done's are facts/saiddone.rs, mood-ask's facts/mood.rs).

use fleetd_infra::filecache::FileStamp;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::time::{civil_from_days, days_from_civil, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};

use super::{read_json_opt, LiveFactContext, LiveReader};

/// The seat, session, compaction, directives, interrupts, beacon, clock, mood, owed-asks, chat-delivery, said-done and
/// session-state readers, by fact name ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("seat.of", read_seat_of), ("seat.chat_name", read_seat_chat_name), ("seat.chat_session", read_seat_chat_session),
    ("seat.record", read_seat_record), ("seat.names", read_seat_names), ("seat.sessions", read_seat_sessions),
    ("seat.holder", read_seat_holder), ("seat.fresh_start_drain", read_seat_fresh_start_drain),
    ("spawn.roles", read_spawn_roles), ("prompt.provenance", read_prompt_provenance),
    ("sessionstart.answer", read_sessionstart_answer), ("compaction.carry", read_compaction_carry),
    ("directives.scope_note", read_directives_scope_note), ("directives.prompt_lines", read_directives_prompt_lines),
    ("refocus.turn", read_refocus_turn), ("ownerask.prompt_lines", read_ownerask_prompt_lines),
    ("interrupts.take", read_interrupts_take), ("beacon.stopped", read_beacon_stopped),
    ("beacon.wake_state", read_beacon_wake_state), ("clock.time", |c, _| Ok(json!(c.now_epoch))),
    ("clock.owner_tomorrow", read_clock_owner_tomorrow), ("mood.checkin", super::mood::read_checkin),
    ("mood.asked", super::mood::read_asked), ("owedasks.due", read_owedasks_due),
    ("owedasks.reviews", read_owed_source), ("owedasks.invites", read_owed_source),
    ("chatdelivery.entry", read_chatdelivery_entry), ("chatdelivery.heads", read_chatdelivery_heads),
    ("chatdelivery.rest", read_chatdelivery_rest), ("saecho.pending", read_saecho_pending),
    ("chatdelivery.helper_line", read_chatdelivery_helper_line),
    ("saiddone.turn", super::saiddone::read_turn), ("saiddone.state", super::saiddone::read_state),
    ("saiddone.clock_due_at", super::saiddone::read_clock_sentence_due_at),
    ("state.session", read_state_session),
];

fn req_seat<'a>(fact: &str, args: &'a Value) -> Result<&'a str, String> {
    args.as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("{fact} wants a seat string"))
}

fn read_seat_fresh_start_drain(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_seats::relaunchqueue::{self as rq, FreshStartDrain};
    let seat = req_seat("seat.fresh_start_drain", args)?;
    let bound_h = ctx
        .settings
        .get(rq::FRESH_START_DRAIN_H)
        .and_then(Value::as_f64)
        .filter(|h| h.is_finite() && *h >= 0.0)
        .unwrap_or(rq::FRESH_START_DRAIN_DEFAULT_H);
    let primary = ctx.front_state_root().join("seats");
    let fallback = ctx.global_dir.join("fleetd-front/seats");
    let Some(doc) = rq::read(&primary, seat)
        .or_else(|| (primary != fallback).then(|| rq::read(&fallback, seat)).flatten())
    else {
        return Ok(Value::Null);
    };
    let since_iso_of = |since: Option<f64>| {
        since
            .and_then(fleetd_seats::record::epoch_ts)
            .or_else(|| doc.get("at").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
    };
    if rq::is_fresh_start(&doc) {
        return Ok(match rq::fresh_start_drain_of(&doc, ctx.now_epoch, bound_h) {
            None => Value::Null,
            Some(FreshStartDrain::Draining { why, since, bound_h }) => {
                json!({"state": "draining", "why": why, "since": since, "since_iso": since_iso_of(since), "bound_h": bound_h})
            }
            Some(FreshStartDrain::Expired { why, since, bound_h }) => {
                json!({"state": "expired", "why": why, "since": Some(since), "since_iso": since_iso_of(Some(since)), "bound_h": bound_h})
            }
        });
    }
    if ![&primary, &fallback].into_iter().any(|dir| fleetd_seats::helperdoor::pauses(dir, seat)) {
        return Ok(Value::Null);
    }
    let why = relaunch_why(&doc);
    let since = rq::queued_epoch(&doc);
    Ok(json!({"state": "draining", "why": why, "since": since, "since_iso": since_iso_of(since), "bound_h": bound_h}))
}

fn relaunch_why(doc: &Map<String, Value>) -> String {
    let args: Vec<&str> = doc
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for pair in args.windows(2) {
        if pair[0] == "--why" && !pair[1].trim().is_empty() {
            return pair[1].trim().to_owned();
        }
    }
    if let Some(why) = doc.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return why.to_owned();
    }
    if let Some(by) = doc.get("by").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return format!("relaunch asked by {by}");
    }
    "queued relaunch".to_owned()
}

/// `seat.holder`: the seat whose live record names pane `handle` (`<front state root>/seats/<seat>.json`'s `handle`), else
/// null. The pane-typing rule asks it beside an orchestration send so a send to a fleet seat's pane gets ONE note naming
/// fleet chat dm, never a refusal; a pane no seat record names, and an unread seat record, answer null — no note.
fn read_seat_holder(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(handle) = args.as_str().map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(Value::Null);
    };
    let dir = ctx.front_state_root().join("seats");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(Value::Null),
    };
    let mut found: Option<String> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let seat = match path.file_stem().and_then(|s| s.to_str()) {
            Some(seat) => seat,
            None => continue,
        };
        if !fleetd_infra::seat_name::valid_name(seat) {
            continue;
        }
        // A record that will not read names no holder: it is no evidence of one.
        let Ok(Some(record)) = read_json_cached(&path) else { continue };
        if record.get("handle").and_then(Value::as_str) != Some(handle) {
            continue;
        }
        // A seat a standing archive set aside holds no pane for this answer.
        if let Ok((None, None)) = fleetd_seats::record::archive_live(&ctx.global_dir, seat) {
            found = Some(seat.to_string());
            break;
        }
    }
    Ok(found.map_or(Value::Null, Value::String))
}

fn single_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}

fn valid_chat_name(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.len() > fleetd_infra::seat_name::SEAT_NAME_MAX { return None; }
    let recut = t.strip_suffix(".keeper").unwrap_or(t);
    fleetd_infra::seat_name::valid_name(recut).then(|| recut.to_string())
}

pub(crate) fn resolved_seat(ctx: &LiveFactContext) -> Option<String> {
    seat_of(ctx.scalars.seat.as_deref(), &ctx.environ, ctx.session_id(), &ctx.state_root, &ctx.chat_dir(), &ctx.global_dir, ctx.front_state_root())
}

pub(crate) fn seat_of(named: Option<&str>, environ: &std::collections::BTreeMap<String, String>, session: Option<&str>,
                      state_root: &std::path::Path, chat_dir: &std::path::Path, global_dir: &std::path::Path,
                      front_root: &std::path::Path) -> Option<String> {
    let seat = seat_named(named, environ, session, state_root, chat_dir, global_dir, front_root)?;
    Some(match session {
        Some(sid) if !seat.ends_with(fleetd_seats::foldswitch::KEEPER_SUFFIX) => fleetd_seats::foldswitch::as_keeper(global_dir, &seat, sid),
        _ => seat,
    })
}

fn seat_named(named: Option<&str>, environ: &std::collections::BTreeMap<String, String>, session: Option<&str>,
              state_root: &std::path::Path, chat_dir: &std::path::Path, global_dir: &std::path::Path,
              front_root: &std::path::Path) -> Option<String> {
    if let Some(s) = named.filter(|s| !s.is_empty()) { return Some(s.to_string()); }
    if let Some(found) = session.and_then(|sid| roster_seat(chat_dir, sid)) { return Some(found); }
    ["FLEET_SEAT", "FLEET_CHAT_NAME", "MELD_CHAT_NAME"].iter()
        .find_map(|key| environ.get(*key).and_then(|v| valid_chat_name(v)))
        .or_else(|| session.and_then(|sid| session_record_seat(state_root, sid)))
        .map(|frozen| current_name(global_dir, front_root, frozen))
}

/// The seat a session's own record (`<state root>/sessions/<sid>.json`) names, as its start wrote it.
pub(crate) fn session_record_seat(state_root: &std::path::Path, session: &str) -> Option<String> {
    Some(session)
        .filter(|sid| single_path_segment(sid))
        .and_then(|sid| read_seat_record_cached(&state_root.join("sessions").join(format!("{sid}.json"))).ok().flatten())
        .and_then(|d| d.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
}

/// A seat name a running process froze at its start, read under the seat's current name. `fleet seat rename A B` moves the
/// record, key, rows and chat, but the process keeps FLEET_CHAT_NAME=A, and its session record says A, until it restarts
/// (which can cost its live helpers). The rename lineage says B ([`fleetd_seats::record::current_names`], the reader the
/// census files renamed processes by and the session title follows). A stays A while a seat record of its own still holds
/// it in the front's register (`<front_root>/seats`), or that record will not read: the census's rule (fleetd-seats
/// `by_current_names`) and the session title's. The lineage costs one stat per call; the register is read only for a
/// name the lineage renamed.
pub(crate) fn current_name(global_dir: &std::path::Path, front_root: &std::path::Path, frozen: String) -> String {
    let current = fleetd_seats::record::current_names(global_dir);
    let Some(now) = current.get(&frozen.to_lowercase()).filter(|now| fleetd_infra::seat_name::valid_name(now)) else { return frozen };
    let register = fleetd_seats::record::Register::new(front_root.join("seats"), global_dir.join("seats")).with_global_dir(global_dir);
    match register.peek_map(&frozen) {
        Ok(None) => now.clone(),
        Ok(Some(_)) | Err(_) => frozen,
    }
}

/// `seatwho.seat_for_session`: the roster's seat whose current session is `session`, else one that held it.
pub(crate) fn roster_seat(chat_dir: &std::path::Path, session: &str) -> Option<String> {
    fleetd_chat::roster::seat_for_session(chat_dir, session)
}

/// `chatdelivery.helper_line`: whether a helper-to-helper row of `seat`'s lane waits, un-seen, for helper `agent`
/// (`fleetd_chat::boundary::helper_line_waits`, the one read the boundary pass says the row with). `chat_delivery.ts`
/// answers a call carrying `agent_id` from it, so the deferral that runs the pass stands only where a line waits: every
/// other tool call of the estate takes the abstain it took before. Args `{seat, agent}`.
fn read_chatdelivery_helper_line(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let field = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (Some(seat), Some(agent)) = (field("seat"), field("agent")) else {
        return Err("chatdelivery.helper_line wants {seat, agent}".to_string());
    };
    let store = fleetd_chat::store::ChatStore::new(ctx.chat_dir(), &ctx.global_dir);
    Ok(json!({ "waits": fleetd_chat::boundary::helper_line_waits(&store, seat, agent) }))
}

#[cfg(test)]
pub(crate) fn rest_sig(global_dir: &std::path::Path, seat: &str) -> Result<Option<String>, ()> {
    rest_sig_at(global_dir, &global_dir.join("fleetd-front"), seat)
}

/// own-stamp: a signature string of dev, ino, len and both times for the seat's own record
fn stat_sig(path: &std::path::Path) -> Result<Option<String>, ()> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
            let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
            Ok(Some(format!("{}:{}:{}:{mtime_ns}:{ctime_ns}", m.dev(), m.ino(), m.len())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

pub(crate) fn rest_sig_at(global_dir: &std::path::Path, front_state_root: &std::path::Path, seat: &str) -> Result<Option<String>, ()> {
    if !fleetd_infra::seat_name::valid_name(seat) {
        return Ok(None);
    }
    let rest = stat_sig(&fleetd_seats::lifecycle::rest_path(global_dir, seat))?;
    let primary = fleetd_seats::relaunchqueue::path(&front_state_root.join("seats"), seat);
    let queue = match stat_sig(&primary) {
        Ok(Some(sig)) => Some(sig),
        _ => {
            let fallback = fleetd_seats::relaunchqueue::path(&global_dir.join("fleetd-front").join("seats"), seat);
            if fallback != primary { stat_sig(&fallback).ok().flatten() } else { None }
        }
    };
    Ok(match (rest, queue) {
        (r, None) => r,
        (None, Some(q)) => Some(format!("q:{q}")),
        (Some(r), Some(q)) => Some(format!("{r}|q:{q}")),
    })
}

pub(crate) fn rest_held(global_dir: &std::path::Path, seat: &str, now: f64) -> bool {
    match fleetd_seats::lifecycle::read_rest(global_dir, seat) {
        fleetd_seats::lifecycle::RestReading::Unreadable(_) => true,
        reading => reading.standing(now).is_some_and(|rec| !fleetd_seats::wake::rest::answers_only(rec)),
    }
}

/// `sessionstart.answer` (`crate::sessionstart::answer`): the caller the duty read natively, through the front's seam; a
/// context with none read answers as a caller with no key.
fn read_sessionstart_answer(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(ctx
        .sessionstart_answer
        .get_or_init(|| {
            let (caller, seam) = ctx.session_start();
            let unread;
            let caller = match caller {
                Some(caller) => caller,
                None => {
                    unread = crate::sessionstart::Caller::read(
                        &ctx.environ,
                        &crate::sessionstart::Reading { key_dir: None, fleet_home: None, seam: None, authenticated: None },
                    );
                    &unread
                }
            };
            crate::sessionstart::answer(&crate::sessionstart::Answering {
                payload: &ctx.payload,
                caller,
                seam,
                global_dir: &ctx.global_dir,
                settings: &ctx.settings,
                daemon_home: ctx.session_start_home.as_deref(),
            })
        })
        .clone())
}

fn read_seat_of(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> { Ok(json!({ "seat": resolved_seat(ctx) })) }

pub(crate) fn chat_name(environ: &std::collections::BTreeMap<String, String>, global_dir: &std::path::Path, front_root: &std::path::Path) -> Option<String> {
    environ.get("FLEET_CHAT_NAME").or_else(|| environ.get("MELD_CHAT_NAME")).and_then(|v| valid_chat_name(v))
        .map(|frozen| current_name(global_dir, front_root, frozen))
}

fn read_seat_chat_name(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(chat_name(&ctx.environ, &ctx.global_dir, ctx.front_state_root()).map_or(Value::Null, Value::String))
}

fn read_seat_chat_session(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let s = ctx.environ.get("FLEET_CHAT_SESSION").filter(|v| !v.is_empty()).map(String::as_str).or_else(|| ctx.session_id());
    Ok(s.map_or(Value::Null, |v| Value::String(v.to_string())))
}

const SEAT_RECORD_CACHE_MAX: usize = 2048;
const SEAT_RECORD_CACHE_MAX_BYTES: usize = 16 << 20;
const SEAT_RECORD_ENTRY_MAX_BYTES: usize = 256 << 10;
const SEAT_RECORD_MAX_BYTES: u64 = 1 << 20;

type SeatRecordCache = fleetd_infra::filecache::StatCache<PathBuf, (Arc<Value>, bool)>;

static SEAT_RECORD_CACHE: OnceLock<Mutex<SeatRecordCache>> = OnceLock::new();

fn seat_record_cache() -> &'static Mutex<SeatRecordCache> {
    SEAT_RECORD_CACHE.get_or_init(|| {
        Mutex::new(
            fleetd_infra::filecache::StatCache::new(SEAT_RECORD_CACHE_MAX)
                .with_max_bytes(SEAT_RECORD_CACHE_MAX_BYTES)
                .with_max_item_bytes(SEAT_RECORD_ENTRY_MAX_BYTES),
        )
    })
}

fn seat_record_entry_bytes(path: &Path, val: &Value) -> usize {
    use fleetd_infra::heap::bytes_of;
    (bytes_of(path) as usize)
        .saturating_add(bytes_of(val) as usize)
        .saturating_add(128)
}

/// Bounded seat-record, live-settings, vendor-comms, and waiter-hint caches for the front's heap census.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, Reading};
    let mut out = Vec::new();
    if let Some(cache) = SEAT_RECORD_CACHE.get() {
        out.push(Reading::new(
            "hooks.seat.records",
            "facts/seat.rs:SEAT_RECORD_CACHE",
            "SEAT_RECORD_CACHE_MAX / SEAT_RECORD_CACHE_MAX_BYTES",
        )
            .bound(SEAT_RECORD_CACHE_MAX)
            .bound_bytes(SEAT_RECORD_CACHE_MAX_BYTES as u64)
            .read(cache, |r, held| {
                r.entries(held.len()).bytes(held.total_bytes() as u64)
            }));
    }
    if let Some(cache) = LIVE_SETTINGS_CACHE.get() {
        out.push(Reading::new("hooks.seat.live_settings", "facts/seat.rs:LIVE_SETTINGS_CACHE", "LIVE_SETTINGS_CACHE_MAX")
            .bound(LIVE_SETTINGS_CACHE_MAX)
            .read(cache, |r, held| {
                let bytes: usize = held
                    .iter()
                    .map(|(k, _, v)| bytes_of(k) as usize + bytes_of(&**v) as usize)
                    .sum();
                r.entries(held.len()).bytes(bytes as u64)
            }));
    }
    out.extend(fleetd_seats::record::vendor_comms_census());
    out.extend(fleetd_seats::census::waiter_hint_census());
    out.extend(super::state_claim::host_dts_census());
    out.extend(crate::settle::runtime_session::census());
    out.extend(crate::settle::counters_census());
    out.push(crate::settle::lifecycle::saecho_pending_census());
    out.extend(crate::settle::prompt::census());
    out
}

pub(crate) fn read_json_cached(path: &Path) -> Result<Option<Arc<Value>>, ()> {
    read_seat_record_cached(path)
}

/// Populate `SEAT_RECORD_CACHE` after this process atomically replaces a JSON file, so rapid follow-up reads
/// within the 2 s settle window hit cache while any external modification invalidates via `FileStamp`.
pub(crate) fn cache_json_written(path: &Path, val: Value) {
    let Some(stamp) = fleetd_infra::filecache::FileStamp::of_file(path) else {
        if let Ok(mut guard) = seat_record_cache().lock() {
            guard.remove(path);
        }
        return;
    };
    if let Ok(mut guard) = seat_record_cache().lock() {
        if stamp.len as usize > SEAT_RECORD_ENTRY_MAX_BYTES {
            guard.remove(path);
        } else {
            let cost = seat_record_entry_bytes(path, &val);
            guard.put(path.to_path_buf(), stamp, (Arc::new(val), true), cost);
        }
    }
}

fn read_seat_record_cached(path: &Path) -> Result<Option<Arc<Value>>, ()> {
    use fleetd_infra::filecache::FileStamp;
    let pre_stamp = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => FileStamp::from_meta(&m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(()),
    };
    let settled = pre_stamp.settled();
    if let Ok(mut guard) = seat_record_cache().lock() {
        if let Some((cached_val, _)) = guard.get_if(path, |s, (_, self_written)| *s == pre_stamp && (settled || *self_written)) {
            return Ok(Some(Arc::clone(cached_val)));
        }
    }
    let (bytes, _, meta) = match fleetd_infra::fs::read_no_follow_meta(path, SEAT_RECORD_MAX_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let val: Value = fleetd_infra::json::decode(&bytes).map_err(|_| ())?;
    let arc = Arc::new(val);
    let post_stamp = FileStamp::from_meta(&meta);
    if bytes.len() > SEAT_RECORD_ENTRY_MAX_BYTES || !meta.file_type().is_file() || !post_stamp.settled() {
        if let Ok(mut guard) = seat_record_cache().lock() {
            guard.remove(path);
        }
    } else if let Ok(mut guard) = seat_record_cache().lock() {
        let cost = seat_record_entry_bytes(path, &arc);
        guard.put(path.to_path_buf(), post_stamp, (Arc::clone(&arc), false), cost);
    }
    Ok(Some(arc))
}

/// `seat.record`: the seat register's record (`<front state root>/seats/<seat>.json`), with `family_word` beside
/// its own fields: the canonical model-family word the seat-naming canon resolves for it
/// (`fleetd_seats::record::family_word` over the `seats.name_families` setting: model, upstream model, family,
/// provider, harness). A native Claude seat's record names no family, and a qwen seat's says `qwen4` where the
/// owner says qwen; both read their family through this word. None resolves: no `family_word`, never a guess.
pub(super) fn read_seat_record(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = req_seat("seat.record", args)?;
    if !fleetd_infra::seat_name::valid_name(seat) {
        return Ok(Value::Null);
    }
    let path = ctx.front_state_root().join("seats").join(format!("{seat}.json"));
    match read_seat_record_cached(&path) {
        Ok(Some(raw)) => match &*raw {
            Value::Object(map) => {
                let mut map = map.clone();
                let key = fleetd_seats::record::NAME_FAMILIES_KEY;
                let words = fleetd_seats::record::name_families_of(ctx.settings.get(key).or_else(|| super::catalog_default(key)));
                if let Ok(word) = fleetd_seats::record::family_word(&fleetd_seats::record::NameFacts::of_map(&map), &words) {
                    map.insert("family_word".into(), Value::String(word));
                }
                Ok(Value::Object(map))
            }
            v => Ok(v.clone()),
        },
        Ok(None) => Ok(Value::Null),
        Err(()) => Ok(json!({ "not_moved": "seat.record_unreadable" })),
    }
}

/// `seat.names`: every seat the register holds a record for (`<front state root>/seats/<seat>.json`, a valid seat name), sorted.
fn read_seat_names(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let mut out: Vec<String> = fs::read_dir(ctx.front_state_root().join("seats")).ok().into_iter().flatten().flatten()
        .filter_map(|e| fleetd_infra::seat_name::record_of(e.file_name().to_str()?).map(str::to_string))
        .filter(|s| fleetd_infra::seat_name::valid_name(s))
        .collect();
    out.sort();
    Ok(Value::Array(out.into_iter().map(Value::String).collect()))
}

/// `prompt.provenance`: whose this UserPromptSubmit prompt is, by what the hook can know when it runs.
fn read_prompt_provenance(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
    let prompt = ctx.payload.get("prompt").and_then(Value::as_str).unwrap_or("");
    let said = if crate::prompt_lanes::classify_prompt_arrival(&ctx.payload, prompt) != "typed" {
        "relayed"
    } else {
        match hook_prompt(&ctx.payload, prompt, &ctx.global_dir, &ctx.settings) {
            HookPrompt::Owner => "owner",
            HookPrompt::Unwritten => "typed",
            HookPrompt::Other => "relayed",
        }
    };
    Ok(Value::String(said.into()))
}

fn read_seat_sessions(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let mut out: Vec<String> = fs::read_dir(ctx.state_root.join("sessions")).ok().into_iter().flatten().flatten()
        .filter_map(|e| { let p = e.path(); (p.extension().and_then(|s| s.to_str()) == Some("json")).then(|| p.file_stem()?.to_str().map(str::to_string)).flatten() })
        .collect();
    out.sort();
    Ok(Value::Array(out.into_iter().map(Value::String).collect()))
}

/// `spawn.roles`: the role names of the selected culture's catalog, the ones a seat home's `agents/<role>.md` is rendered
/// from (fleetd-seats roles). A culture that carries no roles has none; a catalog that does not read is said, never empty.
fn read_spawn_roles(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let name = live_setting(ctx, "fleet.culture").and_then(|v| v.as_str().map(str::to_owned)).filter(|n| !n.is_empty()).unwrap_or_else(|| "plain".into());
    if let Some(dir) = fleetd_store::settings::products::resolve_culture_dir(&ctx.global_dir, &name, None) {
        return Ok(match fleetd_seats::roles::load(&dir) {
            Ok(catalog) => Value::Array(catalog.unwrap_or_default().roles.keys().cloned().map(Value::String).collect()),
            Err(_) => json!({ "not_moved": "seat-identity.roles" }),
        });
    }
    if let Some(arr) = ctx.settings.get("culture.roles").or_else(|| ctx.settings.get("spawn.roles")).and_then(Value::as_array) {
        return Ok(Value::Array(arr.iter().filter_map(|v| v.as_str().map(|s| Value::String(s.to_string()))).collect()));
    }
    Ok(read_json_opt(&ctx.global_dir.join(".state/culture/roles.json")).ok().flatten().filter(Value::is_array).unwrap_or_else(|| json!([])))
}

const LIVE_SETTINGS_CACHE_MAX: usize = 128;
type LiveSettingsEntry = (PathBuf, FileStamp, Arc<Value>);

static LIVE_SETTINGS_CACHE: OnceLock<Mutex<Vec<LiveSettingsEntry>>> = OnceLock::new();

/// Stat-validated, symlink-refusing, 2s-settle-guarded cache of `<global_dir>/settings.json` shared
/// by `live_setting`, `live_carry_settings`, `owed_by::setting`, and `powercompact::Knobs`.
pub(crate) fn live_settings_doc(global_dir: &Path) -> Option<Arc<Value>> {
    let path = global_dir.join("settings.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            if let Some(cache) = LIVE_SETTINGS_CACHE.get() {
                cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != &path);
            }
            return None;
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    let settled = fleetd_infra::time::unix_now_ns().is_some_and(|now| now - mtime_ns.max(ctime_ns) >= 2_000_000_000);
    let cache = LIVE_SETTINGS_CACHE.get_or_init(Default::default);
    if settled {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            fleetd_infra::filecache::touch(&mut held, pos);
            return Some(doc);
        }
    }
    let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
    let doc = Arc::new(fleetd_infra::json::decode::<Value>(&bytes).ok()?);
    let post_ok = settled
        && fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .is_some_and(|m| FileStamp::from_meta(&m) == stamp);
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, _, _)| p != &path);
    if post_ok {
        while held.len() >= LIVE_SETTINGS_CACHE_MAX {
            held.remove(0);
        }
        held.push((path, stamp, Arc::clone(&doc)));
    }
    Some(doc)
}

pub(crate) fn live_setting_in(global_dir: &Path, loaded: &std::collections::BTreeMap<String, Value>, key: &str) -> Option<Value> {
    if let Some(doc) = live_settings_doc(global_dir) {
        if let Some(m) = doc.as_object() {
            if let Some(val) = m.get(key) {
                return Some(val.clone());
            }
        }
    }
    loaded.get(key).cloned()
}

pub(crate) fn live_setting(ctx: &LiveFactContext, key: &str) -> Option<Value> {
    live_setting_in(&ctx.global_dir, &ctx.settings, key)
}

pub(crate) fn live_carry_settings(global_dir: &Path, loaded: &std::collections::BTreeMap<String, Value>) -> std::collections::BTreeMap<String, Value> {
    use fleetd_store::grants::{MAX_CHARS_SETTING, RECORDS_SETTING, RULES_MAX_CHARS_SETTING, RULES_SETTING};
    const LIVE: [&str; 4] = [RECORDS_SETTING, MAX_CHARS_SETTING, RULES_SETTING, RULES_MAX_CHARS_SETTING];
    let held = ["quote_check.record_file", "chat.owner_names", "seats.native_family"];
    let mut out: std::collections::BTreeMap<String, Value> =
        LIVE.iter().chain(&held).filter_map(|k| Some((k.to_string(), loaded.get(*k)?.clone()))).collect();
    let doc = live_settings_doc(global_dir);
    match doc.as_ref().and_then(|d| d.as_object()) {
        Some(doc) => for k in LIVE {
            // A list kept as `{add, drop}` is read over the shipped one, as `fleet settings get` answers it.
            match doc.get(k) {
                Some(v) => out.insert(k.to_string(), fleetd_infra::settings_keyed::resolve_delta(&fleetd_infra::settings_read::fleet_default_words(k), v).map_or_else(|| v.clone(), |w| json!(w))),
                None => out.remove(k),
            };
        },
        None if fs::symlink_metadata(global_dir.join("settings.json")).is_ok() => {
            out.insert(RECORDS_SETTING.to_string(), Value::Null);
        }
        None => {}
    }
    out
}

const NAG_FILE: &str = "precompact-nag.txt";
const NAG_HEAD: &str = "The PreCompact handoff check said:";
const NAG_FRESH_S: f64 = 3600.0;
const NAG_LINE_CHARS: usize = 220;
const NAG_LINES: usize = 4;
pub const UNCOMPOSED_CARRY_HEAD: &str = "[fleet carry] The after-compaction carry (goal, working set, promises, rules) is composed only \
     for a power-compaction fold, and this start is none; the lines below are all it carries.";

fn pending_nag(ctx: &LiveFactContext, sid: &str) -> Option<(String, Value)> {
    let path = crate::settle::session_dir(&ctx.global_dir, sid).join(NAG_FILE);
    let (raw, meta) = fleetd_infra::fs::capture_no_follow(&path).ok()?;
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    if ctx.now_epoch - (mtime_ns as f64 / 1e9) >= NAG_FRESH_S { return None; }
    let text = String::from_utf8_lossy(&raw);
    let cut = |s: String| if s.chars().count() <= NAG_LINE_CHARS { s } else { s.chars().take(NAG_LINE_CHARS - 3).collect::<String>() + "..." };
    let lines: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty()).take(NAG_LINES).map(|l| cut(format!("  {l}"))).collect();
    if lines.is_empty() { return None; }
    let stamp = json!({"session": sid, "dev": meta.dev() as i64, "ino": meta.ino() as i64, "size": meta.len() as i64, "mtime_ns": mtime_ns});
    Some((std::iter::once(NAG_HEAD.to_string()).chain(lines).collect::<Vec<_>>().join("\n"), stamp))
}

/// The seat's own typed lines carried over a compaction for a CLI whose store fleet cannot read (OpenCode): the plugin
/// sends the session's `type: "user"` texts from before the fold in `typed_messages`, newest first. Fleet has no
/// provenance stamp for those, so the block's head says so, and a line fleet itself typed into the pane (panetyped.jsonl,
/// relaytexts, the resume-turn digests, an upkeep opener) or a machine envelope stays out. The room is
/// `compaction.block_chars`, the one budget of the block a seat gets after a compaction.
fn typed_pane_block(ctx: &LiveFactContext, room: usize) -> String {
    let Some(items) = ctx.payload.get("typed_messages").and_then(Value::as_array) else { return String::new() };
    let head = "TYPED IN THIS PANE, not by fleet; the writer is not proven (the seat's own user lines before the compaction, newest first):";
    let block_chars = ctx.settings.get("compaction.block_chars").or_else(|| crate::facts::catalog_default("compaction.block_chars")).and_then(Value::as_i64).filter(|n| *n >= 0).unwrap_or(14_000) as usize;
    let prompts_max = ctx.settings.get("carry.prompts_max").or_else(|| crate::facts::catalog_default("carry.prompts_max")).and_then(Value::as_i64).unwrap_or(4).clamp(0, 20) as usize;
    // The typed block takes at most compaction.block_chars and only what the answer's room leaves after the carry it
    // rides beside (the uncomposed head, recovery pointer, standing grants card, delegated results): the carry never falls off.
    let session = ctx.session_id();
    let ledgers = crate::settle::owner_provenance::Ledgers::new(&ctx.global_dir, ctx.settings.as_ref());
    let overflow = |n: usize| format!("  ({n} older line(s) not shown: compaction.block_chars)");
    // block_chars counts characters, the room is bytes; the overflow line's own bytes are set aside from the start.
    let (mut kept, mut omitted, mut chars, mut bytes) = (Vec::new(), 0usize, head.chars().count(), head.len() + overflow(items.len()).len() + 1);
    for item in items {
        // Fleet's send record is matched by a message's time and whole text. A line that names no readable time, or that the
        // plugin cut, is UNKNOWN and stays out.
        let Some(at) = item.get("at").and_then(Value::as_str).filter(|t| UtcTimestamp::parse_iso_utc(t).is_some()) else { continue };
        if item.get("cut").and_then(Value::as_bool) == Some(true) { continue; }
        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
        let text = text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
        if text.is_empty() { continue; }
        // The openers and upkeep wires are fleet's second look; the send ledgers are the first. A ledger that does not read
        // or holds an unreadable send in the line's window is UNKNOWN, and the line stays out.
        if crate::settle::owner_provenance::opens_a_machine_envelope(text) || crate::settle::owner_provenance::poster_mark(text) || ledgers.fleet_typed_words(text, Some(at), session) != Some(false) {
            continue;
        }
        let line = format!("  - {text}");
        let (c, b) = (line.chars().count() + 1, line.len() + 1);
        if kept.len() >= prompts_max || chars + c > block_chars || bytes + b > room { omitted += 1; continue; }
        (chars, bytes) = (chars + c, bytes + b);
        kept.push(line);
    }
    if kept.is_empty() { return String::new(); }
    let mut out = vec![head.to_string()];
    out.extend(kept);
    if omitted > 0 { out.push(overflow(omitted)); }
    out.join("\n")
}

fn read_compaction_carry(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let carried = ctx.session_id().filter(|s| !s.is_empty()).filter(|_| {
        ctx.payload.get("transcript_path").and_then(Value::as_str).is_some_and(|t| t.ends_with(".jsonl"))
    });
    let inject_on = ctx.settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false);
    let session = ctx.session_id().unwrap_or("");
    let caller_seat = crate::powercompact::caller_seat(ctx.bound.as_ref(), session, || resolved_seat(ctx));
    let (chat_dir, fab_home) = (ctx.chat_dir(), ctx.fab_home());
    let head = match &caller_seat {
        crate::powercompact::CallerSeat::Seat(seat) => {
            crate::powercompact::standing_head(&ctx.global_dir, Some(ctx.front_state_root()), &ctx.settings, seat.as_deref())
        }
        crate::powercompact::CallerSeat::Mismatch { .. } => String::new(),
    };
    let open_rows: Vec<Value> = if inject_on && carried.is_some() {
        match &caller_seat {
            crate::powercompact::CallerSeat::Seat(Some(seat)) => ctx
                .tasks
                .get()
                .filter(|tasks| tasks.root() == ctx.global_dir)
                .and_then(|tasks| {
                    tasks
                        .open_rows_nonblocking(|row| {
                            // Its own rows, and every routed row: DELEGATED RESULTS reads the ones it asked another for.
                            fleetd_tasks::record::owner_of(row).eq_ignore_ascii_case(seat.trim()) || !row.contains_key("state")
                        })
                        .ok()
                        .or_else(|| tasks.native_open_rows_nonblocking(fleetd_tasks::NativeOnly::RoutedNotFolded).ok().flatten())
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let source = ctx.payload.get("source").and_then(Value::as_str);
    let compact = source == Some("compact");
    let beside = if matches!(source, Some("compact" | "resume")) {
        read_sessionstart_answer(ctx, &Value::Null)
            .ok()
            .and_then(|v| v.get("line").and_then(Value::as_str).map(str::len))
            .map_or(0, |n| if n == 0 { 0 } else { n + 2 })
    } else {
        0
    };
    // The plain carry parts (uncomposed head, pending nag, recovery pointer) and the card, sized once so the open
    // P0/P1 row block below fits inside the seat's inline cap on both the fold arm and the plain arm.
    let mut nag_consume = None;
    let plain = match carried {
        None => String::new(),
        Some(sid) if !inject_on => {
            let limit = ctx.settings.get("inject.max_bytes").and_then(Value::as_i64).unwrap_or(200).clamp(0, 200) as usize;
            Some(crate::powercompact::recovery_line(sid)).filter(|p| p.len() <= limit).unwrap_or_default()
        }
        Some(sid) => {
            let nag = pending_nag(ctx, sid).map(|(text, stamp)| { nag_consume = Some(stamp); text });
            [Some(UNCOMPOSED_CARRY_HEAD.to_string()), nag, Some(crate::powercompact::recovery_line(sid))].into_iter().flatten().collect::<Vec<_>>().join("\n")
        }
    };
    let seat_inline = match &caller_seat {
        crate::powercompact::CallerSeat::Seat(s) => s.as_deref(),
        crate::powercompact::CallerSeat::Mismatch { seat } => Some(seat.as_str()),
    };
    let knobs = crate::powercompact::Knobs::new(&ctx.global_dir, &ctx.settings);
    let inline_cap = knobs.inline_max_bytes(seat_inline);
    // What the seat measured as its best (fleetd_seats::best): fold_carry lays its own, this is the plain arm's.
    let best = match &caller_seat {
        crate::powercompact::CallerSeat::Seat(Some(seat)) if inject_on && compact => {
            crate::powercompact::seat_pages(&ctx.global_dir, Some(ctx.front_state_root()), &ctx.settings, seat)
        }
        _ => String::new(),
    };
    let base_parts = [head.as_str(), plain.as_str(), best.as_str()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
    let rows_block = match &caller_seat {
        crate::powercompact::CallerSeat::Seat(Some(seat)) if !open_rows.is_empty() => {
            if inline_cap == 0 {
                fleetd_seats::openrows::p0_p1_block(&open_rows, seat)
            } else {
                let sep = if base_parts.is_empty() { 0 } else { 2 };
                let room = inline_cap.saturating_sub(beside + base_parts.len() + sep);
                if room == 0 {
                    String::new()
                } else {
                    fleetd_seats::openrows::p0_p1_block_within(&open_rows, seat, room)
                }
            }
        }
        _ => String::new(),
    };
    let program = ctx.session_start().0.and_then(|caller| caller.program);
    let page = (inject_on && compact).then(|| crate::sessionstart::page_one(program, &ctx.global_dir, &ctx.settings)).flatten();
    let fold = if inject_on {
        crate::powercompact::fold_carry(
            &ctx.global_dir,
            &ctx.settings,
            &ctx.environ,
            &ctx.payload,
            &caller_seat,
            &head,
            Some(&chat_dir),
            Some(&fab_home),
            ctx.lane.as_deref(),
            ctx.fallback_root.get().map(std::path::PathBuf::as_path),
            beside,
            Some(ctx.now_epoch),
            &open_rows,
            page.as_deref(),
        )?
    } else {
        None
    };
    if let Some(fold) = fold {
        if let Some(staged) = ctx.staged.as_ref() {
            if let Ok(mut staged) = staged.lock() {
                staged.extend(fold.consume.into_iter().chain(fold.score).chain(fold.incident).chain(fold.rules_file));
            }
        }
        return Ok(json!({"text": fold.text, "digest": sha256_hex(fold.text.as_bytes())}));
    }
    let folded = [head.as_str(), plain.as_str(), best.as_str(), rows_block.as_str()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
    let delegated = if inject_on && compact {
        let budget = knobs.delegated_results_bytes();
        match &caller_seat {
            crate::powercompact::CallerSeat::Seat(Some(s)) if budget > 0 => {
                let mut proj = crate::powercompact::delegated::collect_for_seat(
                    &ctx.global_dir,
                    &chat_dir,
                    &fab_home,
                    &ctx.settings,
                    &ctx.environ,
                    &ctx.payload,
                    s,
                    &open_rows,
                );
                let full = proj.as_mut().and_then(|p| p.render(budget));
                let left = match knobs.inline_max_bytes(Some(s)) {
                    0 => None,
                    cap => Some(cap as i64 - beside as i64 - folded.len() as i64),
                };
                crate::powercompact::delegated_within(full, left, |b| {
                    proj.as_mut().and_then(|p| p.render(b.min(budget)))
                })
            }
            _ => None,
        }
    } else {
        None
    };
    // With injection off the person's own words still come back, and nothing else of the fold does.
    let words = match (&caller_seat, carried) {
        (crate::powercompact::CallerSeat::Seat(seat), Some(sid)) if !inject_on && compact => {
            let kept = crate::answer_limit::limit(&ctx.settings, crate::answer_limit::CLAUDE).unwrap_or(usize::MAX);
            let cap = if inline_cap == 0 { kept } else { inline_cap.min(kept) };
            let transcript = ctx.payload.get("transcript_path").and_then(Value::as_str).unwrap_or("");
            crate::powercompact::fallback::words_alone(ctx.front_state_root(), &ctx.global_dir, &ctx.settings, &ctx.environ, sid, transcript, seat.as_deref(), cap.saturating_sub(beside + folded.len() + 4))
        }
        _ => String::new(),
    };
    let folded = [folded, words].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
    let taken = folded.len() + delegated.as_ref().map(|d| d.len() + 2).unwrap_or(0) + beside;
    let typed_room = if inline_cap == 0 { usize::MAX } else { inline_cap.saturating_sub(taken + 2) };
    let skills_raw = (inject_on && compact)
        .then(|| {
            let transcript = ctx.payload.get("transcript_path").and_then(Value::as_str).unwrap_or("");
            let extra_used: Vec<String> = ctx
                .payload
                .get("used_skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .collect();
            let owner_named = carried
                .map(|sid| crate::powercompact::skills::owner_named_skills_for_session(&ctx.global_dir, &ctx.settings, sid))
                .unwrap_or_default();
            crate::powercompact::skills::carry_line_with_used(&ctx.global_dir, &ctx.settings, transcript, &extra_used, &owner_named)
        })
        .filter(|s| !s.is_empty());
    let skills_reserve = skills_raw
        .as_ref()
        .filter(|s| s.len() <= typed_room && (inline_cap == 0 || (s.len() + 2).saturating_mul(4) <= inline_cap))
        .map_or(0, |s| s.len() + 2);
    let typed = typed_pane_block(ctx, typed_room.saturating_sub(skills_reserve));
    let skills_room = typed_room.saturating_sub(if typed.is_empty() { 0 } else { typed.len() + 2 });
    let skills = skills_raw.filter(|s| s.len() <= skills_room);
    // Page one rides when the seat's inline cap has the room; without it the start line beside this note names the file.
    let page_room = skills_room.saturating_sub(skills.as_ref().map_or(0, |s| s.len() + 2));
    let page = page.filter(|p| p.len() <= page_room);
    let text = [Some(typed), Some(folded), delegated, skills, page].into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
    let digest = if text.is_empty() { Value::Null } else { Value::String(sha256_hex(text.as_bytes())) };
    let mut out = Map::from_iter([("text".into(), Value::String(text)), ("digest".into(), digest)]);
    if let Some(stamp) = nag_consume { out.insert("nag_consume".into(), stamp); }
    Ok(Value::Object(out))
}

fn read_directives_scope_note(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let seat = resolved_seat(ctx);
    if let Some(doc) = seat.as_deref().and_then(|s| read_seat_record_cached(&ctx.global_dir.join(".state/directives").join(format!("{s}.scope.json"))).ok().flatten()) {
        return Ok((*doc).clone());
    }
    Ok(super::ownerwords::directives_scope_note(ctx, seat.as_deref()))
}

fn read_directives_prompt_lines(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let seat = resolved_seat(ctx);
    if let Some(doc) = seat.as_deref().and_then(|s| read_seat_record_cached(&ctx.global_dir.join(".state/directives").join(format!("{s}.prompt.json"))).ok().flatten()) {
        let mut out = Map::from_iter([
            ("text".into(), Value::String(doc.get("text").and_then(Value::as_str).unwrap_or("").to_string())),
            ("ids".into(), Value::Array(doc.get("ids").and_then(Value::as_array).cloned().unwrap_or_default())),
        ]);
        for k in ["teach", "bind"] { if let Some(b) = doc.get(k).and_then(Value::as_bool) { out.insert(k.into(), Value::Bool(b)); } }
        return Ok(Value::Object(out));
    }
    Ok(super::ownerwords::directives_prompt_lines(ctx, seat.as_deref()))
}

fn read_refocus_turn(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let Some(sid) = ctx.session_id() else { return Ok(json!({ "line": "", "turn_count": 0, "goal_digest": null })); };
    let enabled = live_setting(ctx, "refocus.enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let every = live_setting(ctx, "refocus.every_turns").and_then(|v| v.as_i64()).unwrap_or(15);
    if !enabled || every <= 0 || ctx.sidechain_agent().is_some() { return Ok(json!({ "line": "", "turn_count": 0, "goal_digest": null })); }
    let seg: String = sid.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect();
    let cpath = ctx.state_root.join(".state/counters").join(format!("{}.json", match seg.trim_matches('.') { "" => "default", s => s }));
    let turns = match read_seat_record_cached(&cpath) { Ok(Some(d)) => d.get("counters").and_then(|c| c.get("refocus.turns")).and_then(Value::as_i64).unwrap_or(0), Ok(None) => 0, Err(()) => return Err("not_moved:refocus.counter".into()) };
    let due = turns + 1 >= every;
    let write = json!({ "session": sid, "expect": turns, "value": if due { 0 } else { turns + 1 } });
    if !due { return Ok(json!({ "line": "", "turn_count": turns, "goal_digest": null, "write": write })); }
    let transcript = ctx.payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty());
    let scan = live_setting(ctx, "carry.scan_bytes").and_then(|v| v.as_i64()).unwrap_or(41_943_040).max(0) as u64;
    let cap = live_setting(ctx, "compaction.owner_last_chars").and_then(|v| v.as_i64()).unwrap_or(2000).max(0) as usize;
    let resolved = super::refocus_goal::resolve_goal(ctx, sid, transcript, scan, cap);
    let owed = resolved_seat(ctx).and_then(|s| {
        const OWED_LINE_CHARS: usize = 700;
        super::owed_by::owed_by(&ctx.global_dir, &ctx.chat_dir(), &ctx.settings, &s, ctx.now_epoch).line(OWED_LINE_CHARS)
    });
    let goal_line = resolved.goal.as_ref().map(|g| g.line.clone());
    let line = [goal_line, owed].into_iter().flatten().collect::<Vec<_>>().join("\n");
    let mut out = Map::from_iter([
        ("line".into(), Value::String(line)),
        ("turn_count".into(), Value::from(turns)),
        ("goal_digest".into(), resolved.goal.as_ref().and_then(|g| g.goal_digest.clone()).map_or(Value::Null, Value::String)),
        ("write".into(), write),
    ]);
    if let Some((session, cursor)) = resolved.cursor {
        out.insert("cursor".into(), json!({ "session": session, "cursor": cursor }));
        if serde_json::to_vec(&out).map_or(true, |b| b.len() > ctx.caps.cap_for("refocus.turn")) {
            out.remove("cursor");
        }
    }
    Ok(Value::Object(out))
}

fn read_ownerask_prompt_lines(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    crate::settle::ownerask::prompt_lines(ctx)
}

fn read_interrupts_take(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = req_seat("interrupts.take", args)?;
    match fleetd_seats::notes::peek(&ctx.global_dir, seat) {
        Ok(seen) => {
            let ids: Vec<Value> = seen.iter().map(|(id, _)| id.clone()).collect();
            let notes: Vec<Value> = seen.into_iter().filter_map(|(_, line)| line.map(Value::String)).collect();
            Ok(json!({ "notes": notes, "ids": ids }))
        }
        Err(why) => Ok(json!({ "unreadable": why })),
    }
}

fn read_beacon_stopped(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = req_seat("beacon.stopped", args)?;
    let val = fleetd_chat::beacons::stopped(&ctx.global_dir, seat, ctx.now_epoch).unwrap_or(Value::Null);
    if let Ok(mut guard) = ctx.beacon_stopped_cache.lock() {
        *guard = Some((seat.to_string(), val.clone()));
    }
    Ok(val)
}

fn beacon_mark_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(false) => String::new(),
        Value::Bool(true) => "True".to_string(),
        Value::Number(n) => if n.as_f64() == Some(0.0) { String::new() } else { n.to_string() },
        Value::String(s) => s.clone(),
        Value::Array(a) if a.is_empty() => String::new(),
        Value::Object(m) if m.is_empty() => String::new(),
        other => other.to_string(),
    }
}

/// Parity with `rules/beacon_stopped.ts::same`: JS `===` plus numeric/boolean equality.
fn beacon_same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(_) | Value::Bool(_), Value::Number(_) | Value::Bool(_)) => {
            let as_num = |v: &Value| match v {
                Value::Bool(true) => Some(1.0),
                Value::Bool(false) => Some(0.0),
                Value::Number(n) => n.as_f64(),
                _ => None,
            };
            matches!((as_num(a), as_num(b)), (Some(x), Some(y)) if x == y)
        }
        _ => false,
    }
}

/// True when `beacon-stopped`'s per-session state already latches `(seat, session, stopped.at)`.
/// In that state `rules/beacon_stopped.ts` is guaranteed to abstain regardless of live wake state,
/// so `beacon.wake_state` can short-circuit before running `/proc` or `Register::vendor_comms()`.
/// Malformed state returns `false` so the rule still reads `state.session` and surfaces its TypeError.
fn beacon_stopped_already_latched(ctx: &LiveFactContext, seat: &str, session: &str) -> bool {
    let path = session_state_path(ctx, "beacon-stopped");
    let Ok(Some(doc_arc)) = read_seat_record_cached(&path) else {
        return false;
    };
    let Some(doc) = doc_arc.as_object() else {
        return false;
    };
    let Some(Value::Object(state)) = doc.get("state") else {
        return false;
    };
    let Some(Value::Array(said)) = state.get("said") else {
        return false;
    };
    if said.is_empty() || !said.iter().all(|m| matches!(m, Value::Array(items) if items.len() == 3)) {
        return false;
    }
    let has_pair = said.iter().any(|m| {
        matches!(m, Value::Array(items) if beacon_mark_text(&items[0]) == seat && beacon_mark_text(&items[1]) == session)
    });
    if !has_pair {
        return false;
    }
    let stopped = ctx
        .beacon_stopped_cache
        .lock()
        .ok()
        .and_then(|g| g.as_ref().filter(|(s, _)| s == seat).map(|(_, v)| v.clone()))
        .unwrap_or_else(|| {
            fleetd_chat::beacons::stopped(&ctx.global_dir, seat, ctx.now_epoch).unwrap_or(Value::Null)
        });
    let Value::Object(row) = stopped else {
        return false;
    };
    let at = row.get("at").unwrap_or(&Value::Null);
    said.iter().any(|m| {
        matches!(
            m,
            Value::Array(items)
                if beacon_mark_text(&items[0]) == seat
                    && beacon_mark_text(&items[1]) == session
                    && beacon_same(&items[2], at)
        )
    })
}

fn read_beacon_wake_state(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let proc = fleetd_seats::census::RealProc::default();
    Ok(beacon_wake_state_with(ctx, args, &proc, &proc.root))
}

pub fn beacon_wake_state_with(
    ctx: &LiveFactContext,
    args: &Value,
    proc: &dyn fleetd_seats::census::ProcFs,
    proc_root: &Path,
) -> Value {
    let seat = args.as_array().and_then(|a| a.first()).and_then(Value::as_str).or_else(|| args.as_str()).unwrap_or("");
    if seat.is_empty() { return json!({ "state": "unread", "standing": [] }); }
    if let Some(session) = args.as_array().and_then(|a| a.get(1)).and_then(Value::as_str) {
        if beacon_stopped_already_latched(ctx, seat, session) {
            return json!({ "state": "waking", "standing": [] });
        }
    }
    // Live-verify the cached waking waiter PID before scanning `.state/beacons/` via `registered_waits`:
    // when a seat has a stale `.stopped.json` beside an active waiter, every tool boundary otherwise
    // re-scans `.state/beacons/` and reads `/proc/<pid>/stat` only to discard `standing_pairs`.
    if fleetd_seats::census::seat_waiter_cached(proc, proc_root, Some(&ctx.global_dir), seat).is_some() {
        return json!({ "state": "waking", "standing": [] });
    }
    let settings = fleetd_chat::settings::Settings::new(&ctx.global_dir);
    let standing_pairs = fleetd_chat::beacons::registered_waits(&fleetd_chat::beacons::registry_dir(&ctx.global_dir), seat, ctx.now_epoch, proc_root, &settings);
    // The walk needs the register's vendor comms: without them a vendor-cli seat's main is not a row, its live waiter
    // reads DEAF, and wake_state says "none" for a seat that is in fact waking (a false "No beacon armed" Stop hold).
    // Evaluated lazily only when a candidate waiter prints to a terminal (`FdKind::Char`), live-verified against cached
    // and registered waiter PID hints first, with a bounded 2 s negative-miss memo for this advisory wake_state read.
    let register = fleetd_seats::record::Register::new(ctx.front_state_root().join("seats"), ctx.global_dir.join("seats")).with_global_dir(ctx.global_dir.clone());
    let hint_pids: Vec<(i32, u64)> = standing_pairs
        .iter()
        .filter_map(|&(pid, start)| Some((i32::try_from(pid).ok()?, start?)))
        .collect();
    let Ok(waiter) = fleetd_seats::census::seat_waiter_with_hints(
        proc,
        proc_root,
        Some(&ctx.global_dir),
        seat,
        &hint_pids,
        std::time::Duration::from_secs(2),
        || register.walk_options(),
    ) else {
        return json!({ "state": "unread", "standing": [], "arm": seat_arm_said(ctx, &register, seat) });
    };
    if waiter.is_some() { return json!({ "state": "waking", "standing": [] }); }
    let standing: Vec<Value> = standing_pairs
        .into_iter()
        .map(|(pid, start)| json!([pid, start]))
        .collect();
    let state = if standing.is_empty() { "none" } else { "registered" };
    json!({ "state": state, "standing": standing, "arm": seat_arm_said(ctx, &register, seat) })
}

fn seat_arm_said(ctx: &LiveFactContext, register: &fleetd_seats::record::Register, seat: &str) -> String {
    let names = register.get_map(seat).ok().flatten().as_ref().map(fleetd_seats::recipe::arm_names).unwrap_or_default();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|k| ctx.settings.get(k).cloned()).said()
}

fn read_clock_owner_tomorrow(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let now_s = UtcTimestamp::now().map(|t| t.unix_parts().0).unwrap_or(ctx.now_epoch as i64);
    let tz = ctx.settings.get("owner.timezone").and_then(Value::as_str).or_else(|| ctx.environ.get("TZ").map(String::as_str)).unwrap_or("UTC");
    let zone = Zone::load(Path::new("/usr/share/zoneinfo"), tz).unwrap_or_else(|_| Zone::utc());
    let (y, m, d) = zone.date_at(now_s);
    let (ty, tm, td) = civil_from_days(days_from_civil(y, m, d) + 1);
    Ok(Value::String(format!("{ty:04}-{tm:02}-{td:02}")))
}

fn read_owedasks_due(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_chat::{deliverable, delivery, owedasks, store::ChatStore};
    let seat = req_seat("owedasks.due", args)?;
    let store = ChatStore::new(ctx.chat_dir(), &ctx.global_dir);
    let names = || {
        let mut set = deliverable::seat_names(seat, &delivery::seat_scope(&store, seat));
        set.extend(fleetd_chat::ackop::recut_led_names(&store.global_dir, seat));
        set
    };
    match owedasks::due(&store, seat, names, ctx.now_epoch, &owedasks::Settings::of(&store)) {
        Ok((rows, stale)) => Ok(json!({ "rows": rows.into_iter().map(|(id, line)| json!([id, line])).collect::<Vec<_>>(), "stale": stale })),
        Err(raise) => {
            let (raised, text) = raise.split_once(": ").unwrap_or(("Exception", raise.as_str()));
            Ok(json!({ "stale": false, "raised": raised, "text": text }))
        }
    }
}

fn read_owed_source(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    req_seat("owedasks", args)?;
    Ok(json!({ "debts": [], "why": null, "ended": [] }))
}

fn read_chatdelivery_entry(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let entry = ctx
        .session_id()
        .and_then(|sid| read_seat_record_cached(&crate::chatdelivery::entry_path(&ctx.global_dir, sid)).ok().flatten())
        .map(|arc| (*arc).clone());
    Ok(json!({ "entry": entry, "now": ctx.now_epoch, "chat_dir": ctx.chat_dir().to_str() }))
}

fn read_chatdelivery_heads(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let heads = args.as_str().filter(|s| !s.is_empty()).and_then(|d| crate::chatdelivery::heads(Path::new(d)));
    Ok(json!({ "heads": heads }))
}

fn read_chatdelivery_rest(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = req_seat("chatdelivery.rest", args)?;
    match rest_sig_at(&ctx.global_dir, ctx.front_state_root(), seat) {
        Ok(sig) => Ok(json!({ "sig": sig })),
        Err(()) => Ok(json!({ "not_moved": "chat-delivery.rest" })),
    }
}

/// `saecho.pending`: the lines past the echo sweep's cursor in the transcript the sweep would read, so the rule runs
/// the sweep exactly when it has something to read. The transcript and the cursor are the sweep's own
/// (settle::lifecycle `echo_transcript`, `open_transcript`, `echo_cursor`): an alias resolves as the sweep resolves it,
/// only a regular file reads, the open never blocks, and the cursor is the one the sweep writes in the chat dir the rule
/// hands (`host.fact("saecho.pending", entry.chat_dir)`). No chat dir, no agent or no transcript: nothing pending.
fn read_saecho_pending(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use crate::settle::lifecycle::{count_pending_transcript_lines, echo_cursor, echo_transcript};
    let none = || Ok(json!({ "lines": 0 }));
    let Some(chat_dir) = args.as_str().filter(|s| !s.is_empty()).map(Path::new) else { return none(); };
    let text = |k: &str| ctx.payload.get(k).and_then(Value::as_str);
    let Some(agent) = text("agent_id").map(str::trim).filter(|s| !s.is_empty()) else { return none(); };
    let session = text("session_id").unwrap_or("");
    let Some(path) = echo_transcript(agent, session, text("transcript_path"), text("agent_transcript_path")) else { return none(); };
    let Some(lines) = count_pending_transcript_lines(&path, echo_cursor(chat_dir, agent, session), &ctx.settings) else { return none(); };
    Ok(json!({ "lines": lines }))
}

fn session_state_path(ctx: &LiveFactContext, rule: &str) -> PathBuf {
    let sid = ctx.session_id().unwrap_or("anon");
    let raw = ctx.sidechain_agent().map_or_else(|| sid.to_string(), |a| format!("{sid}__{a}"));
    let safe: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect();
    ctx.state_root.join("session-state").join(rule).join(format!("{safe}.json"))
}

fn read_state_session(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let rule = args.as_str().filter(|s| !s.is_empty()).ok_or("state.session wants a rule id")?;
    if !single_path_segment(rule) {
        return Err("state.session rule id must be a single path segment".to_owned());
    }
    let held = read_seat_record_cached(&session_state_path(ctx, rule)).ok().flatten();
    let row = held.as_ref().and_then(|doc| doc.as_object());
    Ok(json!({
        "version": row.and_then(|m| m.get("version")).and_then(Value::as_u64).unwrap_or(0),
        "now": ctx.now_epoch,
        "state": row.and_then(|m| m.get("state")).cloned().unwrap_or(Value::Null),
        "epoch": context_epoch(ctx),
    }))
}

/// The session's last context boundary, `{source, vouch, at}`, as the boundary marked it beside the inject seen-state
/// (crate::sessionstart `mark_epoch`): `at` is the marker's own time, so two boundaries never read alike. Null: none stands.
fn context_epoch(ctx: &LiveFactContext) -> Value {
    let Some(sid) = ctx.session_id() else { return Value::Null };
    let home = ctx.environ.get("HOME").map(String::as_str);
    let marker = crate::settle::inject_seen_dir(&ctx.global_dir, &ctx.settings, home).join(format!("{}.json.epoch", fleetd_infra::text::pk_slug(sid, 60)));
    let at = std::fs::metadata(&marker).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let (Some(at), Ok(Some(doc))) = (at, read_seat_record_cached(&marker)) else { return Value::Null };
    json!({ "source": doc.get("source"), "vouch": doc.get("vouch"), "at": at.as_secs_f64() })
}

#[cfg(test)]
mod rest_record_tests {
    use super::rest_sig;
    use serde_json::{json, Map};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-hooks-rest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_rest_fleet_seat_rest_writes_is_the_one_the_hooks_rest_reader_sees() {
        let global = scratch("seen");
        assert_eq!(rest_sig(&global, "Napper"), Ok(None), "no rest yet: nothing to hold");
        fleetd_seats::wake::rest::mark(&global, "napper", "lunch", "owner", "owner", None, 100.0).expect("the rest writes");
        assert!(matches!(rest_sig(&global, "Napper"), Ok(Some(_))), "the hooks' rest reader must see the rest fleet seat rest wrote");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn rest_sig_at_changes_when_relaunch_queue_appears_changes_or_clears() {
        use fleetd_seats::relaunchqueue as rq;
        let global = scratch("relaunch-sig");
        let front = global.join("fleetd-front");
        let seats = front.join("seats");
        std::fs::create_dir_all(&seats).unwrap();
        assert_eq!(super::rest_sig_at(&global, &front, "alice"), Ok(None));

        let mut doc = rq::record("alice", &["alice".into()], "alice", "2026-12-25T05:00:00Z", "p", "/exit", &std::collections::BTreeMap::new(), false);
        rq::write(&seats, "alice", &doc).unwrap();
        let sig1 = super::rest_sig_at(&global, &front, "alice").unwrap();
        assert!(sig1.as_deref().is_some_and(|s| s.starts_with("q:")), "{sig1:?}");

        doc.insert(rq::TAKEN_BACK.into(), json!(123.0));
        rq::write(&seats, "alice", &doc).unwrap();
        let sig2 = super::rest_sig_at(&global, &front, "alice").unwrap();
        assert_ne!(sig2, sig1, "modifying the queue must invalidate chat_delivery.ts quiet cache");

        rq::remove(&seats, "alice");
        assert_eq!(super::rest_sig_at(&global, &front, "alice"), Ok(None));
        let _ = std::fs::remove_dir_all(&global);
    }

    /// The hook engine's own state root is its journal, not the seat register: once the front binds its root,
    /// `seat.record` and `seat.names` read the register there and never the hook root's stale mirror.
    #[test]
    fn seat_record_and_names_read_the_front_register_when_roots_split() {
        let global = scratch("front-register");
        let hooks = global.join(".state/hooks");
        let front = global.join("fleetd-front");
        std::fs::create_dir_all(hooks.join("seats")).unwrap();
        std::fs::create_dir_all(front.join("seats")).unwrap();
        let front_register = fleetd_seats::record::Register::new(front.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut front_record = Map::new();
        front_record.insert("harness".to_owned(), json!("vendor-cli"));
        front_record.insert("family".to_owned(), json!("devin"));
        fleetd_seats::record::put_map(&front_register, "front-seat", &mut front_record).unwrap();
        let hooks_register = fleetd_seats::record::Register::new(hooks.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut stale_record = Map::new();
        stale_record.insert("harness".to_owned(), json!("claude-proxy"));
        fleetd_seats::record::put_map(&hooks_register, "stale-only", &mut stale_record).unwrap();
        let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
        fallback.set(front).unwrap();
        let ctx = crate::facts::LiveFactContext::new(
            global.clone(),
            hooks,
            crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
            crate::Object::new(),
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        )
        .with_fallback_root(fallback);
        let record = super::read_seat_record(&ctx, &serde_json::json!("front-seat")).expect("seat.record answers");
        assert_eq!(record["harness"], serde_json::json!("vendor-cli"), "the front register's record answers: {record}");
        assert_eq!(super::read_seat_record(&ctx, &serde_json::json!("stale-only")), Ok(serde_json::Value::Null));
        assert_eq!(super::read_seat_names(&ctx, &serde_json::Value::Null), Ok(serde_json::json!(["front-seat"])));
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn roster_seat_does_not_reread_settled_roster_and_invalidates_on_change() {
        let dir = scratch("roster-seat-speed");
        let pad = "p".repeat(1_800);
        let mut map = serde_json::Map::new();
        for i in 0..60 {
            let sid = format!("sess-{i:04}");
            map.insert(
                format!("seat-{i:02}"),
                serde_json::json!({
                    "session": sid,
                    "sessions": [sid, format!("hist-{i:04}")],
                    "pad": pad,
                }),
            );
        }
        let roster_path = dir.join(".roster.json");
        std::fs::write(&roster_path, serde_json::to_string_pretty(&serde_json::Value::Object(map.clone())).unwrap()).unwrap();
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        assert_eq!(super::roster_seat(&dir, "sess-0005").as_deref(), Some("seat-05"));
        assert_eq!(super::roster_seat(&dir, "hist-0005").as_deref(), Some("seat-05"));
        assert_eq!(super::roster_seat(&dir, "unknown-sess"), None);

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar")
        };
        let b0 = rchar();
        for _ in 0..20 {
            assert_eq!(super::roster_seat(&dir, "sess-0005").as_deref(), Some("seat-05"));
            assert_eq!(super::roster_seat(&dir, "hist-0005").as_deref(), Some("seat-05"));
        }
        let delta = rchar() - b0;
        assert!(
            delta < 32_000,
            "40x roster_seat on settled 120 KB roster read {delta} bytes (expected < 32 KB; uncached reads > 4.8 MB)"
        );

        // Mutate roster and confirm immediate invalidation (current beats historical, tie by sorted seat name).
        drop(clk);
        map.insert("seat-00".into(), serde_json::json!({ "session": "shared", "sessions": ["shared"] }));
        map.insert("seat-99".into(), serde_json::json!({ "session": "other", "sessions": ["shared"] }));
        let tmp = dir.join(".roster.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap()).unwrap();
        std::fs::rename(&tmp, &roster_path).unwrap();
        assert_eq!(super::roster_seat(&dir, "shared").as_deref(), Some("seat-00"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seat_name_validation_and_path_joins_refuse_dots_slashes_and_empty_keeper() {
        for bad in ["", ".", "..", ".keeper", "..keeper", "...keeper", "a/b", "../x"] {
            assert_eq!(super::valid_chat_name(bad), None, "valid_chat_name({bad:?}) must refuse");
        }
        assert_eq!(super::valid_chat_name("alpha.keeper").as_deref(), Some("alpha"));
        assert_eq!(super::valid_chat_name(".hidden-ok").as_deref(), Some(".hidden-ok"));

        let global = scratch("seat-join-escape");
        let rest_dir = fleetd_seats::lifecycle::rest_dir(&global);
        std::fs::create_dir_all(&rest_dir).unwrap();
        std::fs::write(global.join(".state/escape.json"), "{}").unwrap();
        std::fs::write(rest_dir.join("...json"), "{}").unwrap();
        assert_eq!(rest_sig(&global, "../escape"), Ok(None), "rest_sig must refuse path traversal");
        assert_eq!(rest_sig(&global, ".."), Ok(None), "rest_sig must refuse dotdot");

        let state_root = global.join("state");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::write(state_root.join("escape.json"), r#"{"leaked":true}"#).unwrap();
        std::fs::write(state_root.join("seats/...json"), r#"{"leaked":true}"#).unwrap();
        let ctx = crate::facts::LiveFactContext::new(
            global.clone(),
            state_root,
            crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
            crate::Object::new(),
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        for bad in ["../escape", "..", "."] {
            assert_eq!(
                super::read_seat_record(&ctx, &serde_json::json!(bad)),
                Ok(serde_json::Value::Null),
                "read_seat_record({bad:?}) must refuse traversal and dot names"
            );
        }
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn state_session_saecho_and_seat_of_reject_path_traversal_and_symlinks() {
        let dir = scratch("path-guard");
        let global = dir.join("global");
        let state = dir.join("state");
        std::fs::create_dir_all(global.join(".state/saecho")).unwrap();
        std::fs::create_dir_all(state.join("sessions")).unwrap();
        std::fs::create_dir_all(state.join("session-state/my-rule")).unwrap();

        // Write a decoy file outside .state/saecho and sessions/ that traversal would hit.
        std::fs::write(global.join(".state/escape.cursor"), "999999\n").unwrap();
        std::fs::write(state.join("escape.json"), r#"{"seat":"leaked"}"#).unwrap();
        std::fs::write(state.join("session-state/my-rule/s1.json"), r#"{"version":3,"state":"ok"}"#).unwrap();

        let transcript = dir.join("t.jsonl");
        std::fs::write(&transcript, "a\nb\nc\n").unwrap();
        let sym_transcript = dir.join("t-link.jsonl");
        std::os::unix::fs::symlink(&transcript, &sym_transcript).unwrap();

        // seat_of must reject traversal in session id.
        let empty_env = std::collections::BTreeMap::new();
        assert_eq!(super::seat_of(None, &empty_env, Some("../escape"), &state, &dir.join("chat"), &global, &state), None);

        let make_ctx = |sid: &str, tpath: &std::path::Path| {
            let mut payload = serde_json::Map::new();
            payload.insert("session_id".into(), serde_json::json!(sid));
            payload.insert("transcript_path".into(), serde_json::json!(tpath.to_string_lossy()));
            let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
            crate::facts::LiveFactContext::new(
                global.clone(),
                state.clone(),
                scalars,
                payload,
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
                crate::facts::FactCaps::default(),
                None,
            )
        };

        // state.session rejects traversal rule ids and serves normal rule ids.
        let ctx_ok = make_ctx("s1", &transcript);
        for bad_rule in ["..", ".", "../escape", "a/b", "/etc", "a\\b"] {
            assert!(
                super::read_state_session(&ctx_ok, &serde_json::json!(bad_rule)).is_err(),
                "must reject traversal rule id {bad_rule:?}"
            );
        }
        let ok_state = super::read_state_session(&ctx_ok, &serde_json::json!("my-rule")).unwrap();
        assert_eq!(ok_state["version"], 3);
        assert_eq!(ok_state["state"], "ok");

        // saecho.pending: see saecho_pending_reads_the_sweeps_transcript_and_cursor (it reads what the sweep reads).

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// saecho.pending answers from what the sweep reads: the same approved transcript (a regular-file alias resolves as the sweep resolves it) and the sweep's own cursor in the chat dir it is handed; a FIFO or a directory reads zero without blocking.
    #[test]
    fn saecho_pending_reads_the_sweeps_transcript_and_cursor() {
        let dir = scratch("saecho-shared");
        let global = dir.join("global");
        let chat = dir.join("chat");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        let real = dir.join("real-agent.jsonl");
        std::fs::write(&real, "a\nb\nc\n").unwrap();
        let alias = dir.join("agent-ag1.jsonl");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let pending = |atpath: &std::path::Path| {
            let mut payload = serde_json::Map::new();
            payload.insert("session_id".into(), serde_json::json!("s1"));
            payload.insert("agent_id".into(), serde_json::json!("ag1"));
            payload.insert("agent_transcript_path".into(), serde_json::json!(atpath.to_string_lossy()));
            let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
            let ctx = crate::facts::LiveFactContext::new(
                global.clone(),
                dir.join("state"),
                scalars,
                payload,
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
                crate::facts::FactCaps::default(),
                None,
            );
            super::read_saecho_pending(&ctx, &serde_json::json!(chat.to_string_lossy())).unwrap()["lines"].clone()
        };
        let sweep = || crate::settle::lifecycle::saecho_sweep(&chat, "ag1", "s1", None, Some(alias.to_str().unwrap()), "seat-a").unwrap();
        assert_eq!(pending(&alias), 3, "a regular transcript alias the sweep accepts must not read as zero");
        sweep();
        assert_eq!(pending(&alias), 0, "pending reads the cursor the sweep wrote");
        let mut f = std::fs::OpenOptions::new().append(true).open(&real).unwrap();
        std::io::Write::write_all(&mut f, b"d\n").unwrap();
        assert_eq!(pending(&alias), 1, "a line past the sweep's cursor is pending");
        sweep();
        // The first unread row crosses the former 256 KiB limit; its newline, not just its bytes, makes it pending.
        let row = serde_json::json!({"data": "x".repeat(300 << 10)}).to_string();
        std::io::Write::write_all(&mut f, row.as_bytes()).unwrap();
        assert_eq!(pending(&alias), 0, "a partial row is not pending");
        std::io::Write::write_all(&mut f, b"\n").unwrap();
        assert_eq!(pending(&alias), 1, "the sweep can consume the complete large row");
        sweep();
        assert_eq!(pending(&alias), 0, "the sweep consumed exactly the large row");
        let fifo = dir.join("fifo.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        assert_eq!(pending(&fifo), 0, "a FIFO reads zero without blocking");
        assert_eq!(pending(&dir), 0, "a directory reads zero");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod keeper_step {
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

    #[test]
    fn the_hook_derivation_folds_the_keeper_step_in() {
        let root = std::env::temp_dir().join(format!("fleetd-hooks-keeper-step-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/recuts")).unwrap();
        let doc = serde_json::json!({"seat": "me", "keeper_session": "old", "lead_session": "new", "ended": null});
        std::fs::write(root.join(".state/recuts/me.json"), doc.to_string()).unwrap();
        let env: std::collections::BTreeMap<String, String> = [("FLEET_CHAT_NAME".to_owned(), "me".to_owned())].into();
        let of = |named: Option<&str>, session: Option<&str>| super::seat_of(named, &env, session, &root, &root.join("chat"), &root, &root);
        assert_eq!(of(None, Some("old")).as_deref(), Some("me.keeper"));
        assert_eq!(of(Some("me"), Some("old")).as_deref(), Some("me.keeper"), "an authenticated seat's keeper session too");
        assert_eq!(of(None, Some("new")).as_deref(), Some("me"), "the new session IS the seat");
        assert_eq!(of(None, None).as_deref(), Some("me"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    static SEAT_RECORD_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "linux")]
    #[test]
    fn seat_record_cache_cuts_rchar_and_invalidates_on_change() {
        let _serial = SEAT_RECORD_CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("fleetd-hooks-seat-record-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let rec_path = root.join("seats/bench-seat.json");
        let pad = "p".repeat(12_000);
        let write_rec = |model: &str| {
            let tmp = root.join("seats/bench-seat.json.tmp");
            std::fs::write(&tmp, serde_json::json!({"seat": "bench-seat", "model": model, "pad": pad}).to_string()).unwrap();
            std::fs::rename(&tmp, &rec_path).unwrap();
        };
        write_rec("claude-opus-5-5");
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let ctx = crate::facts::LiveFactContext::new(
            root.clone(),
            root.clone(),
            crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &serde_json::Map::new(), Some("bench-seat")),
            serde_json::Map::new(),
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        // Warm cache
        let first = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
        assert_eq!(first["model"], "claude-opus-5-5");

        let (r0, s0) = thread_io();
        for _ in 0..50 {
            let got = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
            assert_eq!(got["model"], "claude-opus-5-5");
        }
        let (r1, s1) = thread_io();
        let dr = r1 - r0;
        let ds = s1 - s0;
        eprintln!("MEASURE seat_record_50x_cached: rchar={dr} B syscr={ds}");
        assert!(
            dr < 8_192,
            "50x read_seat_record on settled 12 KB record read {dr} bytes / {ds} syscr (expected < 8 KB; uncached > 600 KB)"
        );

        // Mutate and verify immediate invalidation (inside racy window too).
        drop(clk);
        write_rec("gpt-5.4");
        let after = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
        assert_eq!(after["model"], "gpt-5.4");

        // Census must report both entry and byte bounds.
        let readings = super::census();
        assert!(readings.iter().any(|r| {
            r.owner == "hooks.seat.records"
                && r.bound == Some(super::SEAT_RECORD_CACHE_MAX)
                && r.bound_bytes == Some(super::SEAT_RECORD_CACHE_MAX_BYTES as u64)
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seat_record_cache_bounds_total_bytes_and_skips_oversized_values() {
        let _serial = SEAT_RECORD_CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("fleetd-hooks-seat-record-bytes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let oversized = root.join("oversized.json");
        let big_pad = "b".repeat(280 << 10);
        std::fs::write(&oversized, serde_json::json!({"kind": "oversized", "pad": big_pad}).to_string()).unwrap();

        // 85 files * ~220 KiB = ~18.7 MiB (> 16 MiB byte bound) while 85 < 512 entry bound.
        let count = 85usize;
        let pad = "p".repeat(220 << 10);
        let mut paths = Vec::with_capacity(count);
        for idx in 0..count {
            let p = root.join(format!("entry-{idx:03}.json"));
            std::fs::write(&p, serde_json::json!({"idx": idx, "pad": pad}).to_string()).unwrap();
            paths.push(p);
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        // Values over 256 KiB still decode and return normally, but are not retained in the cache.
        let big_val = super::read_json_cached(&oversized).unwrap().expect("oversized file decodes");
        assert_eq!(big_val["kind"], "oversized");
        {
            let guard = super::seat_record_cache().lock().unwrap_or_else(|e| e.into_inner());
            assert!(guard.get_entry(&oversized).is_none(), "values > 256 KiB must not be kept in SEAT_RECORD_CACHE");
        }

        for (idx, p) in paths.iter().enumerate() {
            let val = super::read_json_cached(p).unwrap().expect("entry decodes");
            assert_eq!(val["idx"], idx);
        }

        {
            let guard = super::seat_record_cache().lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                guard.total_bytes() <= super::SEAT_RECORD_CACHE_MAX_BYTES,
                "total_bytes={} exceeded cap {}",
                guard.total_bytes(),
                super::SEAT_RECORD_CACHE_MAX_BYTES
            );
            assert!(
                guard.total_bytes() > 14 << 20,
                "expected cache filled near 16 MiB bound, got {} bytes",
                guard.total_bytes()
            );
            // Siblings read their own records through this cache: only this test's files are counted.
            let kept = paths.iter().filter(|p| guard.get_entry(p.as_path()).is_some()).count();
            assert!(kept < count, "byte bound must evict before 512-entry cap: kept={kept} count={count}");
            assert!(guard.get_entry(&paths[0]).is_none(), "oldest entry must be evicted first");
            assert!(guard.get_entry(&paths[count - 1]).is_some(), "newest entry must remain cached");
        }

        let rec = crate::census_row::of("hooks.seat.records", super::census);
        assert_eq!(rec.bound, Some(super::SEAT_RECORD_CACHE_MAX));
        assert_eq!(rec.bound_bytes, Some(super::SEAT_RECORD_CACHE_MAX_BYTES as u64));
        let reported = rec.bytes.expect("census bytes");
        assert!(
            reported > 0 && reported <= super::SEAT_RECORD_CACHE_MAX_BYTES as u64,
            "census bytes={reported} must stay within bound_bytes={}",
            super::SEAT_RECORD_CACHE_MAX_BYTES
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rapid_set_state_writes_hit_seat_record_cache() {
        let root = std::env::temp_dir().join(format!("seat-wt-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sink = crate::effects::sinks::FleetEffectSink::new(&root, crate::effects::EffectsConfig::default());
        let pad = "v".repeat(10 * 1024);
        let state_path = root.join("session-state/lead-hand/s-rapid.json");
        let start = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for v in 0..25i64 {
            let eff = crate::effects::ValidatedEffect {
                op: "set_state".into(),
                args: serde_json::json!({
                    "rule": "lead-hand", "session": "s-rapid", "expect": v,
                    "value": { "n": v, "pad": &pad }
                }).as_object().unwrap().clone(),
            };
            let rcpt = crate::effects::Receipt { call_id: format!("c{v}"), index: 0 };
            crate::effects::Sink::apply(&sink, &rcpt, &eff).unwrap();
            let got = super::read_json_cached(&state_path).unwrap().expect("cached state");
            assert_eq!(got["version"], v + 1);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(start);
        let _ = std::fs::remove_dir_all(&root);
        assert!(delta < 16 * 1024, "25 rapid set_state + read_json_cached cycles read {delta} B (expected < 16 KiB)");
    }

    #[test]
    fn slow_session_start_scores_from_ask_time_not_composition_time() {
        use serde_json::{json, Value};
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!("fleetd-hooks-fold-asked-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let store = state_root.join(".state").join("powercompact");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&store).unwrap();

        let transcript = root.join("s-fold.jsonl");
        let mut f = std::fs::File::create(&transcript).unwrap();
        writeln!(
            f,
            "{}",
            json!({"type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed",
                   "sessionId": "s-fold", "promptId": "prompt-0", "uuid": "uuid-0",
                   "timestamp": "2026-12-05T08:00:00.000Z", "isSidechain": false,
                   "message": {"role": "user", "content": "the first fold's words"}})
        )
        .unwrap();

        let settings = std::collections::BTreeMap::from([("inject.enabled".into(), json!(true))]);
        let environ = std::collections::BTreeMap::from([
            ("HOME".into(), global.to_string_lossy().into_owned()),
            ("FLEET_CHAT_NAME".into(), "heron".into()),
            ("FLEET_POWER_COMPACT".into(), "1".into()),
        ]);
        let mut payload = crate::Object::new();
        payload.insert("session_id".into(), json!("s-fold"));
        payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
        payload.insert("cwd".into(), json!(global.to_string_lossy()));
        payload.insert("source".into(), json!("compact"));

        let (_hint, pre_eff) = crate::powercompact::precompact(&global, &settings, &environ, &payload, Some("heron"), false);
        crate::powercompact::settle_precompact(&global, &settings, pre_eff.as_ref().expect("precompact effect"));

        // The kept client missed its deadline first and claimed `after-start`.
        let missed = json!({"v": 1, "session_id": "s-fold", "fold_id": "", "after_fold": "start", "status": "fallback", "reason": "no-answer"});
        assert_eq!(fleetd_seats::carry::record_fold_score(&store, &missed).unwrap(), fleetd_seats::carry::FoldScore::Recorded);

        // Simulate SessionStart(compact) asked 2.5 s ago (> FOLD_OWN_SLACK_S), with Claude Code
        // writing this fold's own compact_boundary 0.3 s after the ask.
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let t_ask = now - 2.5;
        let boundary_ts = t_ask + 0.3;
        let secs = boundary_ts.floor() as i64;
        let nanos = ((boundary_ts - secs as f64) * 1e9).clamp(0.0, 999_999_999.0) as u32;
        let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(secs, nanos).unwrap().to_string();
        writeln!(
            f,
            "{}",
            json!({"parentUuid": null, "isSidechain": false, "type": "system", "subtype": "compact_boundary",
                   "content": "Conversation compacted", "uuid": "fold-0", "timestamp": stamp})
        )
        .unwrap();
        drop(f);

        let staged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
        fallback.set(state_root.clone()).unwrap();
        let mut ctx = crate::facts::LiveFactContext::new(
            global.clone(),
            state_root.clone(),
            crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron")),
            payload,
            environ,
            settings,
            crate::facts::FactCaps::default(),
            None,
        )
        .with_staged(std::sync::Arc::clone(&staged))
        .with_fallback_root(fallback);
        ctx.now_epoch = t_ask;

        super::read_compaction_carry(&ctx, &Value::Null).expect("compaction.carry succeeds");
        let score_eff = staged
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.op == crate::powercompact::SCORE)
            .cloned()
            .expect("powercompact_score staged");
        let asked_at = score_eff.args["row"]["asked_at"].as_f64().expect("asked_at present");
        assert!(
            (asked_at - t_ask).abs() < 1e-3,
            "score asked_at ({asked_at}) must reflect call ask time ({t_ask}), not late composition time ({now})"
        );

        crate::powercompact::settle_score(&state_root, &score_eff, std::time::Duration::ZERO, &std::collections::BTreeMap::new());
        let rows: Vec<Value> = std::fs::read_to_string(store.join("scores.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "late fleetd score must dedup on after-start, not add a second row: {rows:?}");
        assert!(
            !store.join("folds").join("s-fold.after-fold-0.json").exists(),
            "late fleetd score must not poison the next fold's after-fold-0 claim"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: a small memory profile takes the owner's words out of a compaction
    #[test]
    fn the_smallest_memory_profile_keeps_every_owner_word() {
        use serde_json::{json, Value};
        let root = std::env::temp_dir().join(format!("fleetd-hooks-profile-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let words: Vec<String> = (0..12).map(|i| format!("owner word number {i:02}")).collect();
        let carried = |label: &str, of: Value| -> String {
            let global = root.join(label).join("_global");
            let state_root = global.join("fleetd-front");
            std::fs::create_dir_all(state_root.join(".state/powercompact")).unwrap();
            let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
            let at = |ago: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(now - ago, 0).unwrap().to_string();
            let mut rows: Vec<String> = words.iter().enumerate().map(|(i, text)| {
                json!({"type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed", "sessionId": "s-small",
                       "promptId": format!("prompt-{i}"), "uuid": format!("uuid-{i}"), "timestamp": at(300 - i as i64), "isSidechain": false,
                       "message": {"role": "user", "content": text}}).to_string()
            }).collect();
            rows.push(json!({"type": "assistant", "sessionId": "s-small", "uuid": "answer-0", "timestamp": at(60),
                             "message": {"role": "assistant", "content": [{"type": "text", "text": "the seat's own newest step"}]}}).to_string());
            let transcript = root.join(label).join("s-small.jsonl");
            std::fs::write(&transcript, rows.join("\n") + "\n").unwrap();
            let settings = std::collections::BTreeMap::from([
                ("inject.enabled".into(), json!(true)),
                ("compaction.profile_of".into(), of),
                ("compaction.profiles".into(), json!(["least:compaction.powercompact_tail_tokens=0", "least:compaction.carry_max_pct=1", "least:compaction.carry_days=1",
                    "least:compaction.powercompact_inline_max_bytes=4000", "least:compaction.rules_chars=0", "least:compaction.practices_chars=0"])),
            ]);
            let environ = std::collections::BTreeMap::from([
                ("HOME".into(), global.to_string_lossy().into_owned()),
                ("FLEET_CHAT_NAME".into(), "heron".into()),
                ("FLEET_POWER_COMPACT".into(), "1".into()),
            ]);
            let mut payload = crate::Object::new();
            for (k, v) in [("session_id", json!("s-small")), ("transcript_path", json!(transcript)), ("cwd", json!(global)), ("source", json!("compact"))] {
                payload.insert(k.into(), v);
            }
            let (_, effect) = crate::powercompact::precompact(&global, &settings, &environ, &payload, Some("heron"), false);
            crate::powercompact::settle_precompact(&global, &settings, effect.as_ref().expect("precompact effect"));
            let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
            fallback.set(state_root.clone()).unwrap();
            let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
            let ctx = crate::facts::LiveFactContext::new(global, state_root, scalars, payload, environ, settings, crate::facts::FactCaps::default(), None)
                .with_fallback_root(fallback);
            super::read_compaction_carry(&ctx, &Value::Null).expect("compaction.carry succeeds").to_string()
        };
        let (today, least) = (carried("today", json!([])), carried("least", json!(["heron=least"])));
        assert!(today.contains("own newest step") && !least.contains("own newest step"), "the profile is read: {today}\n\n{least}");
        for word in &words {
            assert!(least.contains(word.as_str()), "{word} is gone: {least}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: compaction.carry must carry the post-compaction skills line on both power-compact and plain arms
    #[test]
    fn compaction_carry_includes_skills_pointer_on_fold_and_plain_arms() {
        use serde_json::{json, Value};
        let root = std::env::temp_dir().join(format!("fleetd-hooks-skills-carry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("global"), root.join("state"));
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        for sk in ["away", "commonsense", "generalize", "learn", "meld"] {
            let d = global.join("skills-hub").join(sk);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
        }
        let tr = root.join("sess.jsonl");
        let body = [
            json!({"type":"user","uuid":"u1","timestamp":"2026-12-24T12:00:00Z","message":{"role":"user","content":"check this"}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"learn"}}]}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"away"}]}}),
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(&tr, body).unwrap();
        let settings = std::collections::BTreeMap::from([
            ("inject.enabled".into(), json!(true)),
            ("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"])),
        ]);
        let run = |power: bool, with_tr: bool| -> String {
            let mut env = std::collections::BTreeMap::from([("HOME".into(), global.to_string_lossy().into_owned()), ("FLEET_CHAT_NAME".into(), "heron".into())]);
            if power { env.insert("FLEET_POWER_COMPACT".into(), "1".into()); }
            let mut payload = crate::Object::from_iter([("session_id".into(), json!(if power { "s-pow" } else { "s-plain" })), ("cwd".into(), json!(global)), ("source".into(), json!("compact"))]);
            if with_tr { payload.insert("transcript_path".into(), json!(tr)); }
            if power {
                let (_, eff) = crate::powercompact::precompact(&global, &settings, &env, &payload, Some("heron"), false);
                crate::powercompact::settle_precompact(&global, &settings, eff.as_ref().expect("precompact effect"));
            }
            let fb = std::sync::Arc::new(std::sync::OnceLock::new());
            fb.set(state_root.clone()).unwrap();
            let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
            let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings.clone(), crate::facts::FactCaps::default(), None).with_fallback_root(fb);
            super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string()
        };
        let pow = run(true, true);
        assert!(pow.contains("used before compaction: learn") && pow.contains("standing: commonsense, generalize, meld") && !pow.contains("away"), "fold arm: {pow}");
        let plain = run(false, false);
        assert!(plain.contains("standing: away, commonsense, generalize, learn, meld"), "plain arm (opencode/devin): {plain}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: OpenCode carries no transcript_path, so used_skills must ride payload.used_skills and reserve room ahead of typed_messages
    #[test]
    fn plain_compaction_carry_carries_payload_used_skills_ahead_of_long_typed_messages() {
        use serde_json::{json, Value};
        let root = std::env::temp_dir().join(format!("fleetd-hooks-opencode-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("global"), root.join("state"));
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        for sk in ["away", "commonsense", "generalize", "learn", "meld", "onboard", "tdd"] {
            let d = global.join("skills-hub").join(sk);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
        }
        let settings = std::collections::BTreeMap::from([
            ("inject.enabled".into(), json!(true)),
            ("compaction.powercompact_inline_max_bytes".into(), json!(2400)),
            ("compaction.block_chars".into(), json!(2400)),
            ("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"])),
        ]);
        let env = std::collections::BTreeMap::from([
            ("HOME".into(), global.to_string_lossy().into_owned()),
            ("FLEET_CHAT_NAME".into(), "oc-seat".into()),
        ]);
        let long_msg = "owner prompt text ".repeat(55);
        let fill_msg = "short filler line ".repeat(12);
        let payload = crate::Object::from_iter([
            ("session_id".into(), json!("ses_oc_skills")),
            ("cwd".into(), json!(global)),
            ("source".into(), json!("compact")),
            ("used_skills".into(), json!(["onboard", "tdd"])),
            ("typed_messages".into(), json!([
                {"text": long_msg, "at": "2026-12-24T12:03:00Z"},
                {"text": long_msg, "at": "2026-12-24T12:02:00Z"},
                {"text": fill_msg, "at": "2026-12-24T12:01:00Z"},
                {"text": fill_msg, "at": "2026-12-24T12:00:00Z"},
            ])),
        ]);
        let fb = std::sync::Arc::new(std::sync::OnceLock::new());
        fb.set(state_root.clone()).unwrap();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("oc-seat"));
        let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings, crate::facts::FactCaps::default(), None).with_fallback_root(fb);
        let text = super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string();
        assert!(text.contains("used before compaction: onboard, tdd"), "payload.used_skills missing: {text}");
        assert!(text.contains("standing: away, commonsense, generalize, learn, meld"), "standing skills crowded out by typed_messages: {text}");
        assert!(text.len() <= 2400, "carry must still stay inside inline_max_bytes (len={}): {text}", text.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fold_compaction_carry_keeps_owner_named_skills_across_earlier_spans_without_path_false_positives() {
        use serde_json::{json, Value};
        let root = std::env::temp_dir().join(format!("fleetd-hooks-owner-named-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("global"), root.join("state"));
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        for sk in ["away", "build", "fix", "learn", "meld", "orca-cli", "reframe", "sop"] {
            let d = global.join("skills-hub").join(sk);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
        }
        let tr = root.join("sess.jsonl");
        let lines = [
            json!({
                "type": "user",
                "turnOrigin": "human",
                "origin": {"kind": "human"},
                "promptSource": "typed",
                "sessionId": "s-owner-skills",
                "promptId": "prompt-0",
                "uuid": "u-owner-1",
                "isSidechain": false,
                "timestamp": "2026-12-22T11:38:35.641Z",
                "message": {"role": "user", "content": "im /away just food for thought for you to /reframe if needed and use /SOP and $orca-cli (ignore /build/foo, http://host/fix, and/or, /nonexistent-skill)"}
            }),
            json!({
                "type": "user",
                "uuid": "u-peer-1",
                "timestamp": "2026-12-22T12:00:00.000Z",
                "message": {"role": "user", "content": "[fleet chat] peer says /learn"}
            }),
            json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-23T01:00:00.000Z"}),
            json!({"type": "assistant", "timestamp": "2026-12-24T02:00:00.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}}),
            json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-25T13:15:41.000Z"}),
            json!({"type": "attachment", "timestamp": "2026-12-25T13:15:41.018Z", "attachment": {"type": "invoked_skills", "skills": [{"name": "away", "content": "..."}]}}),
        ];
        std::fs::write(&tr, lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let settings = std::collections::BTreeMap::from([
            ("inject.enabled".into(), json!(true)),
            ("skills.front".into(), json!(["away", "build", "fix", "learn", "meld"])),
        ]);
        let env = std::collections::BTreeMap::from([
            ("HOME".into(), global.to_string_lossy().into_owned()),
            ("FLEET_CHAT_NAME".into(), "heron".into()),
            ("FLEET_POWER_COMPACT".into(), "1".into()),
        ]);
        let payload = crate::Object::from_iter([
            ("session_id".into(), json!("s-owner-skills")),
            ("cwd".into(), json!(global)),
            ("source".into(), json!("compact")),
            ("transcript_path".into(), json!(tr)),
        ]);
        let (_, eff) = crate::powercompact::precompact(&global, &settings, &env, &payload, Some("heron"), false);
        crate::powercompact::settle_precompact(&global, &settings, eff.as_ref().expect("precompact effect"));
        let fb = std::sync::Arc::new(std::sync::OnceLock::new());
        fb.set(state_root.clone()).unwrap();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
        let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings, crate::facts::FactCaps::default(), None).with_fallback_root(fb);
        let text = super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string();
        let skills_line = text.lines().find(|l| l.starts_with("SKILLS (reload if needed): ")).unwrap_or("");
        assert!(skills_line.contains("named by owner: "), "missing owner-named skills section: {skills_line}");
        for sk in ["reframe", "sop", "orca-cli"] {
            assert!(skills_line.contains(sk), "owner-named skill `{sk}` missing from SKILLS line: {skills_line}");
        }
        assert!(!skills_line.contains("away") && !skills_line.contains("nonexistent-skill"), "restored/invalid skill leaked: {skills_line}");
        let owner_part = skills_line.split("named by owner: ").nth(1).unwrap_or("").split(';').next().unwrap_or("");
        assert!(!owner_part.contains("build") && !owner_part.contains("fix") && !owner_part.contains("learn"), "path/url/peer false positive in named by owner: {skills_line}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod renamed_seat {
    //! A seat renamed while it runs keeps the name its start froze in its environ (and its session record) until it
    //! restarts; the fact readers read it under its current name from the rename lineage, and leave a name a seat of its
    //! own still holds alone.
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("hooks-renamed-seat-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        root
    }

    /// `fleet seat rename old-seat new-seat`'s lineage: both names point at the actor now called new-seat.
    fn renamed(global: &Path) {
        let doc = serde_json::json!({"v": 1, "by_name": {"old-seat": "a1", "new-seat": "a1"},
            "actors": {"a1": {"canonical_name": "new-seat", "aliases": ["old-seat"]}}});
        std::fs::write(fleetd_seats::record::lineage_path(global), doc.to_string()).unwrap();
    }

    fn env(name: &str) -> BTreeMap<String, String> {
        [("FLEET_CHAT_NAME".to_owned(), name.to_owned())].into()
    }

    #[test]
    fn the_env_name_a_rename_moved_on_reads_as_the_current_one() {
        let root = root("env");
        renamed(&root);
        let of = |env: &BTreeMap<String, String>| super::seat_of(None, env, None, &root, &root.join("chat"), &root, &root);
        assert_eq!(of(&env("old-seat")).as_deref(), Some("new-seat"), "the frozen name reads as the seat's current one");
        assert_eq!(of(&env("OLD-SEAT")).as_deref(), Some("new-seat"), "the lineage is casefolded");
        assert_eq!(of(&env("other-seat")).as_deref(), Some("other-seat"), "a seat no rename moved is unchanged");
        assert_eq!(of(&env("new-seat")).as_deref(), Some("new-seat"));
        assert_eq!(super::chat_name(&env("old-seat"), &root, &root).as_deref(), Some("new-seat"),
            "seat.chat_name, the stamp the Stop's beacon read matches against seat.of, reads the same name");
        assert_eq!(super::chat_name(&env("other-seat"), &root, &root).as_deref(), Some("other-seat"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_record_that_names_the_former_name_reads_as_the_current_one() {
        let root = root("session");
        renamed(&root);
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        std::fs::write(root.join("sessions/s1.json"), r#"{"seat":"old-seat"}"#).unwrap();
        let none = BTreeMap::new();
        assert_eq!(super::seat_of(None, &none, Some("s1"), &root, &root.join("chat"), &root, &root).as_deref(), Some("new-seat"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_former_name_a_record_still_holds_is_that_seats_own() {
        let root = root("reused");
        renamed(&root);
        let front = root.join("fleetd-front");
        std::fs::create_dir_all(front.join("seats")).unwrap();
        std::fs::write(front.join("seats/old-seat.json"), r#"{"seat":"old-seat","harness":"claude-native"}"#).unwrap();
        let of = |front: &Path| super::seat_of(None, &env("old-seat"), None, &root, &root.join("chat"), &root, front);
        assert_eq!(of(&front).as_deref(), Some("old-seat"), "a record of its own under the name keeps it");
        std::fs::write(front.join("seats/old-seat.json"), "not json").unwrap();
        assert_eq!(of(&front).as_deref(), Some("old-seat"), "a record that will not read proves no rename");
        std::fs::remove_file(front.join("seats/old-seat.json")).unwrap();
        assert_eq!(of(&front).as_deref(), Some("new-seat"), "the register the front keeps is the one read");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_lineage_leaves_every_name_alone() {
        let root = root("none");
        let of = super::seat_of(None, &env("old-seat"), None, &root, &root.join("chat"), &root, &root);
        assert_eq!(of.as_deref(), Some("old-seat"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
