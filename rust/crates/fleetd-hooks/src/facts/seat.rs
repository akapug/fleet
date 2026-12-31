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
    ("seat.record", read_seat_record), ("seat.names", read_seat_names),
    ("seat.holder", read_seat_holder), ("seat.fresh_start_drain", read_seat_fresh_start_drain),
    ("spawn.roles", read_spawn_roles), ("prompt.provenance", read_prompt_provenance),
    ("sessionstart.answer", read_sessionstart_answer), ("compaction.carry", read_compaction_carry),
    ("directives.scope_note", read_directives_scope_note), ("directives.prompt_lines", read_directives_prompt_lines),
    ("refocus.turn", read_refocus_turn), ("ownerask.prompt_lines", read_ownerask_prompt_lines),
    ("interrupts.take", read_interrupts_take), ("beacon.stopped", read_beacon_stopped),
    ("beacon.wake_state", read_beacon_wake_state), ("clock.time", |c, _| Ok(json!(c.now_epoch))),
    ("clock.owner_tomorrow", read_clock_owner_tomorrow), ("mood.checkin", super::mood::read_checkin),
    ("mood.asked", super::mood::read_asked), ("mood.lead_sentence", super::mood::read_lead_sentence),
    ("owedasks.due", read_owedasks_due),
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
    let bound_h = rq::FRESH_START_DRAIN_DEFAULT_H;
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
        .map(|frozen| fleetd_seats::record::current_name(global_dir, front_root, frozen))
}

/// The seat a session's own record (`<state root>/sessions/<sid>.json`) names, as its start wrote it.
pub(crate) fn session_record_seat(state_root: &std::path::Path, session: &str) -> Option<String> {
    Some(session)
        .filter(|sid| crate::settle::lifecycle::safe_component(sid))
        .and_then(|sid| read_seat_record_cached(&state_root.join("sessions").join(format!("{sid}.json"))).ok().flatten())
        .and_then(|d| d.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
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
        .map(|frozen| fleetd_seats::record::current_name(global_dir, front_root, frozen))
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
    use fleetd_store::grants::{RECORDS_SETTING, RULES_MAX_CHARS_SETTING, RULES_SETTING};
    const LIVE: [&str; 3] = [RECORDS_SETTING, RULES_SETTING, RULES_MAX_CHARS_SETTING];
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
        let text = text.trim_matches(fleetd_infra::shell::is_py_space);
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
                staged.extend(fold.consume.into_iter().chain(fold.score).chain(fold.rules_file));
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
            let kept = crate::answer_limit::limit(None, crate::answer_limit::CLAUDE).unwrap_or(usize::MAX);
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
    const REFOCUS_EVERY_TURNS: i64 = 15;
    let every = ctx.refocus_every_turns.unwrap_or(REFOCUS_EVERY_TURNS);
    if !enabled || every <= 0 || ctx.sidechain_agent().is_some() { return Ok(json!({ "line": "", "turn_count": 0, "goal_digest": null })); }
    let seg: String = sid.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect();
    let cpath = ctx.state_root.join(".state/counters").join(format!("{}.json", match seg.trim_matches('.') { "" => "default", s => s }));
    let turns = match read_seat_record_cached(&cpath) { Ok(Some(d)) => d.get("counters").and_then(|c| c.get("refocus.turns")).and_then(Value::as_i64).unwrap_or(0), Ok(None) => 0, Err(()) => return Err("not_moved:refocus.counter".into()) };
    let due = turns + 1 >= every;
    let write = json!({ "session": sid, "expect": turns, "value": if due { 0 } else { turns + 1 } });
    if !due { return Ok(json!({ "line": "", "turn_count": turns, "goal_digest": null, "write": write })); }
    let transcript = ctx.payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty());
    /// Trailing transcript bytes scanned for carry/refocus; formerly `carry.scan_bytes`.
    const CARRY_SCAN_BYTES: u64 = 41_943_040;
    let scan = CARRY_SCAN_BYTES;
    const OWNER_LAST_CHARS: usize = 2000;
    let cap = OWNER_LAST_CHARS;
    let resolved = super::refocus_goal::resolve_goal(ctx, sid, transcript, scan, cap);
    let owed = resolved_seat(ctx).and_then(|s| {
        const OWED_LINE_CHARS: usize = 700;
        super::owed_by::owed_by_with_ttl(
            &ctx.global_dir,
            &ctx.chat_dir(),
            &s,
            ctx.now_epoch,
            ctx.owed_cache_s,
            ctx.tasks.get().cloned(),
        )
        .line(OWED_LINE_CHARS)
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
    if !crate::settle::lifecycle::safe_component(rule) {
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
#[path = "../../tests/unit/facts/seat/rest_record_tests.rs"]
mod rest_record_tests;

#[cfg(test)]
#[path = "../../tests/unit/facts/seat/keeper_step.rs"]
mod keeper_step;

#[cfg(test)]
#[path = "../../tests/unit/facts/seat/renamed_seat.rs"]
mod renamed_seat;
