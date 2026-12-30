
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript::{compact_boundary, open as open_transcript, record_epoch};
use serde_json::{json, Map, Value};

use super::condense;
use super::owners::{self, py_str, OwnerReader, OwnerWord};
use super::render::{self, Carry};
use super::replies;
use super::practices;
use super::score;
use super::*;
use crate::effects::ValidatedEffect;
use crate::facts::truthy;

/// The effect PreCompact's answer carries its capture in, written once the answer has left ([`settle_precompact`]).
pub const PRECOMPACT: &str = "powercompact_precompact";
/// The effect a carried fold's answer marks its consumption with ([`settle_consume`]).
pub const CONSUME: &str = "powercompact_consume";
pub const RULES_FILE: &str = "powercompact_rules";
/// `resumeturn.PRECOMPACT_WAIT_S`: the bounded wait on the resume state's lock.
const PRECOMPACT_WAIT: Duration = Duration::from_secs(2);
/// `_SINCE_NEEDLES`: the bytes a Claude line must hold to be a compact boundary, owner word, or post-PreCompact tail turn.
const SINCE_NEEDLES: [&str; 4] = [fleetd_infra::transcript::BOUNDARY_NEEDLE, "\"queued_command\"", "\"user\"", "\"assistant\""];

use fleetd_infra::time::now_epoch as now;
fn random_hex16() -> String { fleetd_infra::crypto::random_bytes::<16>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_default() }
fn witness_sha(session: &str, epoch: &str, attempt: &str, len: u64) -> String { sha256_hex(format!("{session}|{epoch}|{attempt}|{len}").as_bytes()) }
fn map_u64(m: &Map<String, Value>, k: &str) -> Option<u64> { m.get(k).filter(|v| !v.is_boolean()).and_then(Value::as_u64) }
fn map_f64(m: &Map<String, Value>, k: &str) -> Option<f64> { m.get(k).filter(|v| !v.is_boolean()).and_then(Value::as_f64) }
fn parse_epoch_str(ts: &str) -> Option<f64> { UtcTimestamp::parse_rfc3339(ts).or_else(|| UtcTimestamp::parse_iso_utc(ts)).map(UtcTimestamp::as_unix_f64) }
fn write_pyjson_line(path: &Path, val: &Value, indent: Option<usize>) { write_text(path, &(fleetd_infra::pyjson::dumps_value(val, indent, true) + "\n")); }
fn join_blocks<'a>(parts: impl IntoIterator<Item = &'a str>) -> String { parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n") }

const RESUMETURN_CACHE_CAP: usize = 16;

struct ResumeStoreEntry {
    stamp: FileStamp,
    self_written: bool,
    doc: Arc<Value>,
}

static RESUMETURN_CACHE: OnceLock<Mutex<Vec<(PathBuf, ResumeStoreEntry)>>> = OnceLock::new();

fn resumeturn_cache() -> &'static Mutex<Vec<(PathBuf, ResumeStoreEntry)>> {
    RESUMETURN_CACHE.get_or_init(Default::default)
}

fn evict_resumeturn_cache(path: &Path) {
    if let Some(cache) = RESUMETURN_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

pub(super) fn cached_resumeturn(global_dir: &Path) -> Option<Arc<Value>> {
    let path = global_dir.join(".state").join("resumeturn.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            evict_resumeturn_cache(&path);
            return None;
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let settled = stamp.settled();
    {
        let mut held = resumeturn_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held
            .iter()
            .position(|(p, e)| p == &path && e.stamp == stamp && (e.self_written || settled))
        {
            let doc = Arc::clone(&held[pos].1.doc);
            fleetd_infra::filecache::touch(&mut held, pos);
            return Some(doc);
        }
    }
    let bytes = read_regular(&path).ok()?;
    let doc = Arc::new(fleetd_infra::json::decode::<Value>(&bytes).ok()?);
    if settled && fs::symlink_metadata(&path).is_ok_and(|post| post.file_type().is_file() && FileStamp::from_meta(&post) == stamp) {
        let mut held = resumeturn_cache().lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(
            &mut held,
            RESUMETURN_CACHE_CAP,
            (path, ResumeStoreEntry { stamp, self_written: false, doc: Arc::clone(&doc) }),
            |a, b| a.0 == b.0,
        );
    }
    Some(doc)
}

// --- PreCompact ------------------------------------------------------------------------------------------------------

/// `compaction_key`: the resume-state key one session's compaction is accounted under.
fn compaction_key(seat: Option<&str>, session: &str) -> String {
    seat.filter(|s| !s.is_empty()).map_or_else(|| format!("session:{}", session.chars().take(8).collect::<String>()), str::to_string)
}

/// The entry that holds `session`'s own compaction for `seat`. A rename while one is under way leaves it under the old
/// name, so the seat's former names (the rename lineage) are looked under too: the newest there is of this session, else
/// the seat's own key. Another session's entry is never taken, nor one under a name that is not this seat's.
pub(crate) fn resume_key(global_dir: &Path, store: Option<&Map<String, Value>>, seat: Option<&str>, session: &str) -> String {
    let own = compaction_key(seat, session);
    let names = crate::facts::seat_names(global_dir, &global_dir.join("fleetd-front"), seat);
    let mine = |key: &str| key == own || names.iter().any(|name| name.eq_ignore_ascii_case(key));
    store
        .into_iter()
        .flatten()
        .filter(|(key, _)| mine(key))
        .filter_map(|(key, entry)| {
            let pre = entry.get("precompact")?;
            (pre.get("session")?.as_str()? == session).then(|| (key, pre.get("at").and_then(Value::as_f64).unwrap_or(0.0)))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map_or_else(|| own.clone(), |(key, _)| key.clone())
}

/// `_transcript_position`: (length, inode, device) of a regular transcript file.
fn transcript_position(transcript: &str) -> Option<(u64, u64, u64)> {
    let meta = fs::metadata(transcript).ok().filter(fs::Metadata::is_file)?;
    Some((meta.len(), meta.ino(), meta.dev()))
}

/// `collect_open_obligations` with no resident kernel: `compaction.recovery_receipt` over the transcript's tail (the typed
/// obligation snapshots, folded by id and revision; a partial or conflicting revision is UNKNOWN, never open; an
/// unreadable line opens nothing). Bounded by `carry.commitment_chars`, `carry.commitments_max`, and `carry.window_s`.
#[cfg(test)]
fn open_obligations(transcript: &str, scan: u64) -> Vec<Value> {
    open_obligations_bounded(transcript, scan, 420, 8, 21_600, now())
}

fn open_obligations_bounded(
    transcript: &str,
    scan: u64,
    commitment_chars: usize,
    commitments_max: usize,
    window_s: i64,
    now_epoch: f64,
) -> Vec<Value> {
    const STATES: [&str; 6] = ["open", "discharged", "completed", "cancelled", "handed_off", "breached"];
    if commitments_max == 0 {
        return Vec::new();
    }
    let Ok(mut fh) = open_transcript(transcript) else { return Vec::new() };
    let Ok(size) = fh.seek(SeekFrom::End(0)) else { return Vec::new() };
    let start = size.saturating_sub(scan);
    let mut raw = Vec::new();
    if fh.seek(SeekFrom::Start(start)).is_err() || fh.take(scan).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    if !raw.ends_with(b"\n") || lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let (mut latest, mut uncertain): (BTreeMap<String, Map<String, Value>>, std::collections::BTreeSet<String>) = Default::default();
    for line in lines {
        let row = match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
            Ok(Value::Object(m)) => m,
            _ if line.trim().is_empty() => continue,
            _ => return Vec::new(),
        };
        if row.get("isSidechain").is_some_and(truthy) || !matches!(row.get("type").and_then(Value::as_str), Some("promise" | "obligation")) { continue; }
        let Some(key) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) else { continue };
        let Some(rev) = row.get("revision").filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|r| *r >= 1) else {
            uncertain.insert(key);
            continue;
        };
        if !row.get("state").and_then(Value::as_str).is_some_and(|s| STATES.contains(&s)) {
            uncertain.insert(key);
            continue;
        }
        match latest.get(&key).and_then(|o| o.get("revision")).and_then(Value::as_i64) {
            Some(old) if rev == old && latest.get(&key) != Some(&row) => { uncertain.insert(key); }
            Some(old) if rev <= old => {}
            _ => { latest.insert(key, row); }
        }
    }
    let snapshots: Vec<Value> = latest.iter().filter(|(k, _)| !uncertain.contains(*k)).map(|(_, r)| Value::Object(r.clone())).collect();
    let receipt = sha256_hex(fleetd_infra::pyjson::dumps_value(&json!([snapshots, uncertain]), None, true).as_bytes());
    let cutoff = now_epoch - (window_s.max(0) as f64);
    let mut open: Vec<(f64, Value)> = snapshots.iter()
        .filter(|r| r.get("state").and_then(Value::as_str) == Some("open") && r.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()))
        .filter(|r| {
            r.as_object()
                .and_then(record_epoch)
                .is_none_or(|ts| ts >= cutoff)
        })
        .map(|r| {
            let rev = r.get("revision").filter(|v| truthy(v)).map_or_else(|| receipt.clone(), |v| py_str(Some(v), ""));
            let raw_text = py_str(r.get("text"), "");
            let clipped = if raw_text.chars().count() <= commitment_chars {
                raw_text
            } else {
                let keep = commitment_chars.saturating_sub(3);
                format!("{}...", raw_text.chars().take(keep).collect::<String>())
            };
            let ts = r.as_object().and_then(record_epoch).unwrap_or(now_epoch);
            (ts, json!({"id": py_str(r.get("id"), "?"), "revision": rev, "text": clipped}))
        })
        .collect();
    open.sort_by(|a, b| b.0.total_cmp(&a.0));
    open.into_iter().take(commitments_max).map(|(_, v)| v).collect()
}

/// `collect_live_workers`: the session's live background worker records (`<session dir>/live-workers.json`).
fn live_workers(global_dir: &Path, session: &str) -> Vec<Value> {
    if session.is_empty() { return Vec::new(); }
    let Ok(bytes) = read_regular(&crate::settle::session_dir(global_dir, session).join("live-workers.json")) else { return Vec::new() };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Array(items)) => items.into_iter().filter(|w| w.get("pid").is_some_and(|p| p.is_i64() || p.is_u64())).collect(),
        _ => Vec::new(),
    }
}

/// PreCompact (and a plugin-served PostCompact, which fires no PreCompact): the steering hint for a power-compact
/// main thread, and the capture its settlement writes.
pub fn precompact(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    post_compact: bool,
) -> (Option<String>, Option<ValidatedEffect>) {
    precompact_in(None, global_dir, settings, environ, payload, seat, post_compact)
}

/// [`precompact`] with the front's bound `state_root` so a Claude-harness seat record under a custom `state_root`
/// carries by default without an `optin-seats.json` entry (matching [`fold_carry`] and [`fallback::seed`]).
pub fn precompact_in(
    state_root: Option<&Path>,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    post_compact: bool,
) -> (Option<String>, Option<ValidatedEffect>) {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty());
    let (session, transcript) = (text("session_id"), text("transcript_path"));
    if session.is_empty() || (post_compact && (payload.get("compact_summary") != Some(&json!("")) || agent.is_some())) {
        return (None, None);
    }
    let mut knobs = Knobs::new(global_dir, settings);
    if let Some(root) = state_root {
        knobs = knobs.with_state_root(root);
    }
    let is_devin = environ
        .get("FLEET_AGENT_HARNESS")
        .is_some_and(|h| h.trim().eq_ignore_ascii_case("devin"))
        || seat
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| fleetd_seats::carryoptin::record_of(state_root, global_dir, s))
            .is_some_and(|rec| {
                rec.get("cli").and_then(Value::as_str).is_some_and(|c| c.eq_ignore_ascii_case("devin"))
                    || rec.get("family").and_then(Value::as_str).is_some_and(|f| f.eq_ignore_ascii_case("devin"))
            });
    let (at, attempt, position) = (now(), random_hex16(), transcript_position(transcript));
    let power = agent.is_none() && (knobs.enabled(environ, seat) || (is_devin && knobs.enabled_for_devin(environ, seat)));
    let (obligations, workers, cuts) = if power {
        let chars: usize = 420;
        let max_n: usize = 8;
        let win_s: i64 = 21_600;
        (
            if is_devin { Vec::new() } else { open_obligations_bounded(transcript, knobs.handoff_tail_bytes(), chars, max_n, win_s, at) },
            live_workers(global_dir, session),
            crate::aftlog::cuts_for(global_dir, session, crate::aftlog::CARRY_CUTS),
        )
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let epoch = fleetd_infra::pyjson::float_repr(at);
    if power && !post_compact {
        // The plugin reads the carry file while this compaction runs and the whole publish follows the answer: what he took
        // back since the last publish is out of both files before the compaction starts.
        fallback::refresh_head(state_root, global_dir, settings, session, seat);
    }
    let hint = (power && !post_compact).then(|| {
        let withdrawn = condense::active_withdrawals(global_dir, settings);
        let words = condense::substitute_withdrawn_owner_words(&owners::cached(global_dir, session), &withdrawn);
        let witness = witness_sha(session, &epoch, &attempt, position.map_or(0, |p| p.0));
        // Ahead of the shared text, whose end is what a full hint cuts.
        let mut instructions = knobs.summary_instructions(seat, session);
        if let Some(memory) = seat.and_then(|s| fleetd_seats::expert_demotb::in_summary(state_root, global_dir, s, session)) { instructions = format!("{memory}\n{instructions}"); }
        render::steering_hint(&Carry {
            session_id: session, compact_epoch: &epoch, carry_attempt: &attempt, witness_sha: &witness,
            owner_words: &words, relayed: &[], obligations: &obligations, workers: &workers,
            recent_tail: &[], tail_window_s: 0, transcript_path: transcript, recent_tail_fault: "", cuts: &cuts,
        }, &instructions, DEFAULT_STEERING_MAX_BYTES)
    });
    let family = if is_devin { "devin" } else { "claude" };
    let effect = ValidatedEffect::from_value(&json!({"op": PRECOMPACT, "args": {"capture": {
        "session": session, "seat": seat, "family": family, "trigger": text("trigger"), "agent": agent, "transcript": transcript, "at": at,
        "attempt": attempt, "position": position.map(|(len, ino, dev)| json!([len, ino, dev])), "power": power,
        "obligations": obligations, "workers": workers, "cuts": cuts,
    }}})).ok();
    (hint, effect)
}

/// Once PreCompact's answer has left: `note_precompact`'s resume record (every main or subagent thread), then for a
/// power-compact main thread `write_manifest`. Fail-open: a write that does not happen leaves the fold to its banner.
/// Answers whether the resume record landed (the manifest's own write stays best-effort, as documented).
pub fn settle_precompact(global_dir: &Path, settings: &BTreeMap<String, Value>, effect: &ValidatedEffect) -> bool {
    let Some(cap) = effect.args.get("capture").and_then(Value::as_object) else { return false };
    let text = |k: &str| cap.get(k).and_then(Value::as_str).unwrap_or("");
    let session = text("session");
    let seat = cap.get("seat").and_then(Value::as_str);
    let position = cap.get("position").and_then(Value::as_array).and_then(|p| match p.as_slice() {
        [a, b, c] => Some((a.as_u64()?, b.as_u64()?, c.as_u64()?)),
        _ => None,
    });
    let at = cap.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let mut rec = json!({"session": session, "trigger": text("trigger"), "agent": cap.get("agent").cloned().unwrap_or(Value::Null),
                         "at": at, "carry_attempt": text("attempt")});
    if let Some((len, ino, dev)) = position {
        rec["transcript_len"] = json!(len);
        rec["transcript_ino"] = json!(ino);
        rec["transcript_dev"] = json!(dev);
    }
    let recorded = note_precompact(global_dir, &compaction_key(seat, session), rec);
    if !recorded || cap.get("power") != Some(&Value::Bool(true)) {
        return recorded;
    }
    let knobs = Knobs::new(global_dir, settings);
    let transcript = text("transcript");
    let reader = OwnerReader::new(global_dir);
    let family = cap.get("family").and_then(Value::as_str).unwrap_or("claude");
    if family == "devin" {
        let rec = seat
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| fleetd_seats::carryoptin::record_of(None, global_dir, s));
        let store = rec.as_ref().and_then(fleetd_seats::devinstore::store_of);
        let worktree = rec.as_ref().and_then(|r| r.get("worktree")).and_then(Value::as_str);
        let carry_days = super::lineage::DAYS_DEFAULT;
        let captured_at = now();
        let own = owners::capture_devin(
            global_dir,
            (!transcript.is_empty()).then_some(transcript),
            store.as_deref(),
            worktree,
            session,
            carry_days,
            captured_at,
            &reader,
        );
        let cut = position.map_or(0, |p| p.0);
        let epoch = fleetd_infra::pyjson::float_repr(at);
        let witness = witness_sha(session, &epoch, text("attempt"), cut);
        let withdrawn = condense::active_withdrawals(global_dir, settings);
        let heard = super::lineage::across_sessions(global_dir, settings, seat, session, own, captured_at, true);
        let words = condense::substitute_withdrawn_owner_words(&heard.words, &withdrawn);
        let relayed = collect_relayed_directives(global_dir, settings, seat, captured_at, &withdrawn);
        let manifest = json!({
            "v": 1, "family": "devin", "session_id": session, "seat": seat.unwrap_or(""), "compact_epoch": epoch,
            "carry_attempt": text("attempt"), "trigger": if text("trigger").is_empty() { "auto" } else { text("trigger") },
            "transcript_path": transcript, "transcript_size": cut, "witness_sha": witness,
            "captured_at": captured_at, "owner_words": words.iter().map(OwnerWord::to_json).collect::<Vec<_>>(),
            "relayed_directives": relayed,
        });
        write_pyjson_line(&manifest_path(global_dir, session), &manifest, Some(2));
        return recorded;
    }
    let snap = owners::capture(global_dir, transcript, position, session, &reader);
    let epoch = fleetd_infra::pyjson::float_repr(at);
    let witness = witness_sha(session, &epoch, text("attempt"), snap.cut);
    let window = knobs.tail_window_s(seat);
    let (raw_tail, pending_tools, tail_fault) = if snap.cursor.is_some() {
        recent_tail_with_pending(&knobs, transcript, window, now(), snap.cut, position.map(|p| (p.2, p.1)))
    } else {
        // Capture found no readable transcript with the witnessed position: a read fault is named, a moved cut is not.
        let fault = match (position, open_transcript(transcript)) {
            (Some(_), Err(e)) => Some(format!("transcript unreadable: {}", fleetd_infra::unit_census::io_class(&e))),
            _ => None,
        };
        (Vec::new(), BTreeMap::new(), fault)
    };
    let withdrawn = condense::active_withdrawals(global_dir, settings);
    let heard = super::lineage::across_sessions(global_dir, settings, seat, session, snap.words, now(), true);
    let words = condense::substitute_withdrawn_owner_words(&heard.words, &withdrawn);
    let tail = condense::substitute_withdrawn_tail(&raw_tail, &withdrawn);
    let captured_at = now();
    let relayed = collect_relayed_directives(global_dir, settings, seat, captured_at, &withdrawn);
    let mut manifest = json!({
        "v": 1, "family": "claude", "session_id": session, "seat": seat.unwrap_or(""), "compact_epoch": epoch,
        "carry_attempt": text("attempt"), "trigger": if text("trigger").is_empty() { "auto" } else { text("trigger") },
        "transcript_path": transcript, "transcript_size": snap.cut, "transcript_cursor": snap.cursor, "witness_sha": witness,
        "captured_at": captured_at, "owner_words": words.iter().map(OwnerWord::to_json).collect::<Vec<_>>(),
        "relayed_directives": relayed, "open_obligations": cap.get("obligations").cloned().unwrap_or(json!([])),
        "live_workers": cap.get("workers").cloned().unwrap_or(json!([])), "aftlog_cuts": cap.get("cuts").cloned().unwrap_or(json!([])),
        "tail_window_s": window, "recent_tail": tail,
        "recent_tail_fault": tail_fault,
    });
    if !pending_tools.is_empty() {
        manifest["pending_tool_uses"] = json!(pending_tools);
    }
    write_pyjson_line(&manifest_path(global_dir, session), &manifest, Some(2));
    recorded
}

pub fn hook_compact(
    state_root: Option<&Path>,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    post_compact: bool,
) -> Option<fleetd_seats::duty::CompactEnd> {
    let (hint, effect) = precompact_in(state_root, global_dir, settings, environ, payload, seat, post_compact);
    let effect = effect?;
    let power = effect.args.get("capture").and_then(|c| c.get("power")).and_then(Value::as_bool).unwrap_or(false);
    let recorded = settle_precompact(global_dir, settings, &effect);
    Some(fleetd_seats::duty::CompactEnd { hint, power, recorded })
}

/// `note_precompact`'s one state touch, under the resume state's lock (`<global>/.state/resumeturn.json.lock`), waited for
/// at most [`PRECOMPACT_WAIT`]. A store that does not read strictly is never rebuilt over: nothing is written.
fn note_precompact(global_dir: &Path, key: &str, rec: Value) -> bool {
    let path = global_dir.join(".state").join("resumeturn.json");
    if fs::create_dir_all(global_dir.join(".state")).is_err() {
        return false;
    }
    let Ok(_held) = LockGuard::exclusive_until(&global_dir.join(".state").join("resumeturn.json.lock"), Instant::now() + PRECOMPACT_WAIT, Duration::from_millis(5)) else {
        return false;
    };
    let cached_map = fs::symlink_metadata(&path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|meta| {
            let stamp = FileStamp::from_meta(&meta);
            let settled = stamp.settled();
            let mut held = resumeturn_cache().lock().unwrap_or_else(|e| e.into_inner());
            let pos = held
                .iter()
                .position(|(p, e)| p == &path && e.stamp == stamp && (e.self_written || settled))?;
            let map = held[pos].1.doc.as_object().cloned()?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(map)
        });
    let mut store = match cached_map {
        Some(m) => m,
        None => match read_regular(&path) {
            Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
                Ok(Value::Object(m)) => m,
                _ => {
                    evict_resumeturn_cache(&path);
                    owners::evict_typed_injection_digests(&path);
                    crate::settle::owner_provenance::evict_resumeturn_injections(&path);
                    return false;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => {
                evict_resumeturn_cache(&path);
                owners::evict_typed_injection_digests(&path);
                crate::settle::owner_provenance::evict_resumeturn_injections(&path);
                return false;
            }
        },
    };
    let entry = store.entry(key.to_string()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    // Both the main fold and the native auto-resume reader vouch from precompact.
    // Keep the latest helper breadcrumb without replacing either reader's witness.
    let slot = if rec.get("agent").is_some_and(|agent| !agent.is_null()) { "precompact_subagent" } else { "precompact" };
    entry[slot] = rec;
    let doc = Value::Object(store);
    let body = fleetd_infra::pyjson::dumps_value(&doc, None, false);
    if replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 }).is_err() {
        evict_resumeturn_cache(&path);
        owners::evict_typed_injection_digests(&path);
        crate::settle::owner_provenance::evict_resumeturn_injections(&path);
        return false;
    }
    if let Ok(post) = fs::symlink_metadata(&path) {
        if post.file_type().is_file() {
            let post_stamp = FileStamp::from_meta(&post);
            let digests = doc.as_object().and_then(owners::extract_typed_injection_digests);
            {
                let mut held = resumeturn_cache().lock().unwrap_or_else(|e| e.into_inner());
                fleetd_infra::filecache::hold_newest(
                    &mut held,
                    RESUMETURN_CACHE_CAP,
                    (path.clone(), ResumeStoreEntry { stamp: post_stamp, self_written: true, doc: Arc::new(doc) }),
                    |a, b| a.0 == b.0,
                );
            }
            owners::seed_typed_injection_digests(&path, post_stamp, digests.clone());
            crate::settle::owner_provenance::seed_resumeturn_injections(&path, post_stamp, digests);
            return true;
        }
    }
    evict_resumeturn_cache(&path);
    owners::evict_typed_injection_digests(&path);
    crate::settle::owner_provenance::evict_resumeturn_injections(&path);
    true
}

/// Extracts assistant text and condensed tool calls (command + outcome hint) from one non-sidechain transcript record,
/// updating `tool_uses` with any `tool_use` blocks seen.
fn collect_tail_from_record(
    rec: &Map<String, Value>,
    ts: &str,
    tool_uses: &mut HashMap<String, (usize, String)>,
    next_tool_seq: &mut usize,
    out_assistant: &mut Vec<Value>,
    out_tools: &mut Vec<Value>,
) {
    if ["isSidechain", "isMeta", "isCompactSummary", "isSynthetic", "synthetic"]
        .iter()
        .any(|k| rec.get(*k).is_some_and(truthy))
    {
        return;
    }
    let content = rec.get("message").and_then(|m| m.get("content"));
    match rec.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            for b in content.and_then(Value::as_array).into_iter().flatten() {
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let (Some(id), Some(name)) = (
                        b.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        b.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    ) {
                        let seq = *next_tool_seq;
                        *next_tool_seq = next_tool_seq.saturating_add(1);
                        tool_uses.insert(id.to_owned(), (seq, condense::summarize_tool_use(name, b.get("input"))));
                    }
                }
            }
            let text = content_text(content);
            if !text.trim().is_empty() && !text.contains(render::VERBATIM_TAG) {
                let mut item = json!({"kind": "assistant", "ts": ts, "text": clip(&text, 2048)});
                if let Some(u) = rec.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    item["id"] = json!(u);
                }
                out_assistant.push(item);
            }
        }
        Some("user") => {
            let tr_blocks: Vec<&Value> = content
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .collect();
            let single = tr_blocks.len() == 1;
            for b in tr_blocks {
                let tool_use_id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                let command = (!tool_use_id.is_empty())
                    .then(|| tool_uses.remove(tool_use_id).map(|(_, cmd)| cmd))
                    .flatten();
                let mut raw = content_text(b.get("content"));
                if raw.trim().is_empty() && single {
                    raw = condense::tool_result_fallback_output(rec);
                }
                if raw.contains(render::VERBATIM_TAG) {
                    continue;
                }
                let is_error = b.get("is_error").is_some_and(truthy)
                    || (single && condense::tool_result_interrupted(rec));
                let mut exit_code = if single { condense::extract_exit_code(rec) } else { None };
                if exit_code.is_none() && !is_error && condense::is_shell_command(command.as_deref()) {
                    exit_code = Some(0);
                }
                if raw.trim().is_empty() && command.is_none() && exit_code.is_none() && !is_error {
                    continue;
                }
                let outcome = condense::extract_tool_outcome_hint_with_meta(&raw, exit_code, is_error);
                let condensed = condense::format_condensed_tool_call(command.as_deref(), raw.len(), &outcome);
                let text = match condense::struct_trim_tool_output(&raw) {
                    Some(trimmed) => format!("{condensed}\n{}", trimmed.text),
                    None => condensed,
                };
                let mut item = json!({
                    "kind": "tool_result",
                    "ts": ts,
                    "outcome": outcome,
                    "raw_bytes": raw.len(),
                    "text": text,
                });
                if !tool_use_id.is_empty() {
                    item["id"] = json!(tool_use_id);
                } else if let Some(u) = rec.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    item["id"] = json!(u);
                }
                if let Some(cmd) = command {
                    item["command"] = json!(cmd);
                }
                out_tools.push(item);
            }
        }
        _ => {}
    }
}

/// `extract_recent_tail` for a Claude transcript: the seat's own assistant text and condensed tool calls (command +
/// concise outcome hint) inside `window_s` before `now` (always preserving at least `MIN_KEEP_COMMANDS` recent tool
/// calls even when older than `window_s`), read from the last `compaction.powercompact_tail_scan_bytes` before the
/// witnessed cut, chronological.
#[cfg(test)]
fn recent_tail(knobs: &Knobs<'_>, transcript: &str, window_s: i64, now: f64, cut: u64, want: Option<(u64, u64)>) -> Vec<Value> {
    recent_tail_with_pending(knobs, transcript, window_s, now, cut, want).0
}

/// A TURN THE PROVIDER REFUSED IS NOT CARRIED: when the newest answer in `body` is a content refusal, each tail
/// item made from a result of the refused request keeps its command and says only that the result was withheld. A
/// carry that kept the words would have the compacted session refused again.
fn withhold_refused(body: &str, items: &mut [Value]) {
    if !body.contains("PROVIDER-REFUSAL") {
        return;
    }
    let mut recs: Vec<(i64, Value)> = body
        .lines()
        .zip(1..)
        .filter_map(|(line, n)| Some((n, fleetd_infra::json::decode::<Value>(line.trim().as_bytes()).ok()?)))
        .filter(|(_, rec)| !rec.get("isSidechain").is_some_and(truthy))
        .collect();
    let Some(report) = fleetd_seats::fold::withhold_refused_turn(&mut recs) else { return };
    let mut ids = std::collections::BTreeSet::new();
    for (_, rec) in recs.iter().filter(|(n, _)| report.lines.contains(n)) {
        ids.extend(fleetd_seats::fold::results(rec));
        ids.extend(rec.get("uuid").and_then(Value::as_str).map(str::to_owned));
    }
    let said = fleetd_seats::fold::withheld_result(&report.code);
    for item in items.iter_mut().filter(|i| i["kind"] == "tool_result" && i["id"].as_str().is_some_and(|id| ids.contains(id))) {
        let raw_bytes = item["raw_bytes"].as_u64().unwrap_or(0) as usize;
        item["text"] = json!(condense::format_condensed_tool_call(item["command"].as_str(), raw_bytes, &said));
        item["outcome"] = json!(said);
    }
}

fn recent_tail_with_pending(
    knobs: &Knobs<'_>,
    transcript: &str,
    window_s: i64,
    now: f64,
    cut: u64,
    want: Option<(u64, u64)>,
) -> (Vec<Value>, BTreeMap<String, String>, Option<String>) {
    let scan = DEFAULT_TAIL_SCAN_BYTES;
    recent_tail_with_scan(transcript, window_s, now, cut, want, scan, knobs.settings)
}

/// Bounded condensed working tail for `<session>.fallback.carry.full.txt` (read inline by `plugins/fleet-carry`).
pub(super) fn fallback_recent_tail(
    transcript: &str,
    window_s: i64,
    cut: u64,
    want: Option<(u64, u64)>,
    scan_bytes: u64,
    settings: &BTreeMap<String, Value>,
) -> Vec<Value> {
    recent_tail_with_scan(transcript, window_s, now(), cut, want, scan_bytes, settings).0
}

fn recent_tail_with_scan(
    transcript: &str,
    window_s: i64,
    now: f64,
    cut: u64,
    want: Option<(u64, u64)>,
    scan: u64,
    settings: &BTreeMap<String, Value>,
) -> (Vec<Value>, BTreeMap<String, String>, Option<String>) {
    if transcript.is_empty() || window_s <= 0 || cut == 0 {
        return (Vec::new(), BTreeMap::new(), None);
    }
    let want_window = scan.max(1).saturating_add(1);
    let start = cut.saturating_sub(want_window);
    let tail_cached = match crate::transcript_tail::read_tail(Path::new(transcript), want_window, settings) {
        Ok(tail) => tail,
        Err(e) => return (Vec::new(), BTreeMap::new(), Some(format!("transcript unreadable: {}", fleetd_infra::unit_census::io_class(&e)))),
    };
    if want.is_some_and(|w| (tail_cached.dev, tail_cached.ino) != w) || tail_cached.size < cut {
        return (Vec::new(), BTreeMap::new(), None);
    }
    let fallback_buf: Vec<u8>;
    let raw: &[u8] = if tail_cached.file_start <= start {
        let rel_start = (start - tail_cached.file_start) as usize;
        let rel_end = (cut - tail_cached.file_start) as usize;
        &tail_cached.as_slice()[rel_start..rel_end]
    } else {
        let mut fh = match open_transcript(transcript) {
            Ok(fh) => fh,
            Err(e) => return (Vec::new(), BTreeMap::new(), Some(format!("transcript unreadable: {}", fleetd_infra::unit_census::io_class(&e)))),
        };
        let meta = match fh.metadata() {
            Ok(meta) => meta,
            Err(e) => return (Vec::new(), BTreeMap::new(), Some(format!("transcript unreadable: {}", fleetd_infra::unit_census::io_class(&e)))),
        };
        if want.is_some_and(|w| (meta.dev(), meta.ino()) != w) || meta.len() < cut {
            return (Vec::new(), BTreeMap::new(), None);
        }
        let mut owned = vec![0u8; (cut - start) as usize];
        if let Err(e) = fh.seek(SeekFrom::Start(start)).and_then(|_| fh.read_exact(&mut owned)) {
            return (Vec::new(), BTreeMap::new(), Some(format!("transcript unreadable: {}", fleetd_infra::unit_census::io_class(&e))));
        }
        fallback_buf = owned;
        &fallback_buf
    };
    let mut body: &[u8] = raw;
    if start > 0 {
        body = body.iter().position(|b| *b == b'\n').map_or(&[], |nl| &body[nl + 1..]);
    }
    if !body.ends_with(b"\n") {
        match body.iter().rposition(|b| *b == b'\n') {
            Some(nl) => body = &body[..nl + 1],
            None => return (Vec::new(), BTreeMap::new(), None),
        }
    }
    let cutoff = now - window_s as f64;
    let body = String::from_utf8_lossy(body);
    let mut tool_uses: HashMap<String, (usize, String)> = HashMap::new();
    let mut next_tool_seq = 0usize;
    let mut older_tools: Vec<Value> = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    let mut in_window_tools = 0usize;
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { continue };
        let ts = ["timestamp", "ts", "created_at"].iter().find_map(|k| rec.get(*k).filter(|v| truthy(v))).map(|v| py_str(Some(v), "")).unwrap_or_default();
        let Some(ep) = parse_epoch_str(&ts) else { continue };
        if ep > now + 60.0 {
            continue;
        }
        let mut asst = Vec::new();
        let mut tools = Vec::new();
        collect_tail_from_record(&rec, &ts, &mut tool_uses, &mut next_tool_seq, &mut asst, &mut tools);
        if ep < cutoff {
            older_tools.extend(tools);
        } else {
            items.extend(asst);
            in_window_tools += tools.len();
            items.extend(tools);
        }
    }
    if in_window_tools < condense::MIN_KEEP_COMMANDS && !older_tools.is_empty() {
        let need = condense::MIN_KEEP_COMMANDS - in_window_tools;
        let skip = older_tools.len().saturating_sub(need);
        let mut merged: Vec<Value> = older_tools.into_iter().skip(skip).collect();
        merged.extend(items);
        items = merged;
    }
    if items.len() > 200 {
        items.drain(..items.len() - 200);
    }
    condense::drop_superseded_reads(&mut items);
    withhold_refused(&body, &mut items);
    let mut remaining: Vec<(usize, String, String)> = tool_uses
        .into_iter()
        .map(|(id, (seq, cmd))| (seq, id, cmd))
        .collect();
    remaining.sort_by_key(|item| std::cmp::Reverse(item.0));
    let pending: BTreeMap<String, String> = remaining
        .into_iter()
        .take(16)
        .map(|(_, id, cmd)| (id, cmd))
        .collect();
    (items, pending, None)
}

pub(super) fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Object(m) if matches!(m.get("type").and_then(Value::as_str), Some("text" | "input_text" | "output_text")) => {
                    m.get("text").and_then(Value::as_str).map(str::to_string)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `_clip_tail_text`.
fn clip(text: &str, max_bytes: usize) -> String {
    let raw = text.trim();
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut cut = max_bytes;
    while !raw.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n... [clipped {} bytes]", raw[..cut].trim_end(), raw.len() - max_bytes)
}

// --- SessionStart(compact) -------------------------------------------------------------------------------------------

/// What `_since` found past a manifest's capture.
struct Since {
    aged: bool,
    boundaries: usize,
    boundary_at: Vec<Option<f64>>,
    /// Chronological assistant/tool tail items appended after PreCompact.
    newer_tail: Vec<Value>,
}

/// Hard raw byte safety ceiling for streaming `since()` when skipping `file-history-snapshot` lines,
/// so a pathological multi-GB jump still bounds I/O.
const STALE_SCAN_RAW_CEILING_BYTES: u64 = 128 * 1024 * 1024;
const STALE_SCAN_RAW_MULTIPLIER: u64 = 8;
const STALE_SCAN_BUF_BYTES: usize = 64 * 1024;
const SNAPSHOT_TYPE_EDGE_BYTES: usize = 4096;

fn has_unescaped_marker(slice: &[u8], needle: &[u8]) -> bool {
    let mut off = 0;
    while off + needle.len() <= slice.len() {
        let Some(rel) = slice[off..].windows(needle.len()).position(|w| w == needle) else {
            break;
        };
        let pos = off + rel;
        if pos == 0 || slice[pos - 1] != b'\\' {
            return true;
        }
        off = pos + 1;
    }
    false
}

fn edge_has_marker(raw: &[u8], needles: &[&[u8]]) -> bool {
    let n = raw.len();
    if n <= SNAPSHOT_TYPE_EDGE_BYTES * 2 {
        return needles.iter().any(|needle| has_unescaped_marker(raw, needle));
    }
    let head = &raw[..SNAPSHOT_TYPE_EDGE_BYTES];
    let tail = &raw[n - SNAPSHOT_TYPE_EDGE_BYTES..];
    needles.iter().any(|needle| has_unescaped_marker(head, needle) || has_unescaped_marker(tail, needle))
}

/// True for Claude Code `file-history-snapshot` JSONL records (carrying no owner words, boundaries, or tail items).
/// Checks unescaped `"type":"file-history-snapshot"` / `"type": "file-history-snapshot"` at the head or tail (covering
/// both Claude Code's native field order and sorted-key JSON), while never matching quoted text in user/assistant turns.
fn is_file_history_snapshot(raw: &[u8]) -> bool {
    const SNAPSHOT_MARKERS: [&[u8]; 2] = [
        b"\"type\":\"file-history-snapshot\"",
        b"\"type\": \"file-history-snapshot\"",
    ];
    const NON_SNAPSHOT_TYPES: [&[u8]; 6] = [
        b"\"type\":\"user\"",
        b"\"type\": \"user\"",
        b"\"type\":\"assistant\"",
        b"\"type\": \"assistant\"",
        b"\"type\":\"system\"",
        b"\"type\": \"system\"",
    ];
    edge_has_marker(raw, &SNAPSHOT_MARKERS) && !edge_has_marker(raw, &NON_SNAPSHOT_TYPES)
}

/// `_since`: the transcript past `manifest`'s capture, its owner words and their replies brought into `words` (oldest first); None when the manifest is not bound to this transcript (no cursor,
/// another file, a rewritten cut) or more non-snapshot bytes were appended than one answer-path read takes.
fn since(knobs: &Knobs<'_>, manifest: &Map<String, Value>, transcript: &str, now: f64, words: &mut Vec<OwnerWord>) -> Option<Since> {
    let msize = map_u64(manifest, "transcript_size")?;
    let cursor = manifest.get("transcript_cursor")?.as_object()?;
    let (offset, dev, ino) = (map_u64(cursor, "offset")?, map_u64(cursor, "dev")?, map_u64(cursor, "ino")?);
    if offset > msize { return None; }
    let start = fleetd_infra::transcript::manifest_cut_start(msize, offset);
    let max_scan = DEFAULT_STALE_SCAN_BYTES;
    let raw_ceiling = max_scan
        .saturating_mul(STALE_SCAN_RAW_MULTIPLIER)
        .min(STALE_SCAN_RAW_CEILING_BYTES.max(max_scan));

    // Prefer the warm bounded transcript_tail cache (0 B settled / small overlap probe / delta)
    // before opening and re-reading up to 16 MiB cold on SessionStart(compact).
    let tail_hit = if crate::transcript_tail::hold_bytes(knobs.settings) > 0 {
        fleetd_infra::fs::shared_target(Path::new(transcript))
            .ok()
            .and_then(|target| {
                let meta = fs::symlink_metadata(&target).ok().filter(fs::Metadata::is_file)?;
                if (meta.dev(), meta.ino()) != (dev, ino) || meta.len() < msize {
                    return None;
                }
                let want = meta.len() - start;
                if want > max_scan {
                    return None;
                }
                let tail = crate::transcript_tail::read_tail(&target, want, knobs.settings).ok()?;
                if (tail.dev, tail.ino) == (dev, ino)
                    && tail.size >= msize
                    && tail.file_start <= start
                    && tail.size - start <= max_scan
                {
                    Some(tail)
                } else {
                    None
                }
            })
    } else {
        None
    };

    let session = manifest.get("session_id").and_then(Value::as_str).unwrap_or("");
    let mut reader: Option<OwnerReader> = None;
    let mut tool_uses: HashMap<String, (usize, String)> = manifest
        .get("pending_tool_uses")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), (0usize, s.to_owned()))))
                .collect()
        })
        .unwrap_or_default();
    let mut next_tool_seq = 1usize;

    let process_line = |raw: &[u8],
                        out: &mut Since,
                        words: &mut Vec<OwnerWord>,
                        reader: &mut Option<OwnerReader>,
                        tool_uses: &mut HashMap<String, (usize, String)>,
                        next_tool_seq: &mut usize|
     -> bool {
        if is_file_history_snapshot(raw) {
            return false;
        }
        let line = String::from_utf8_lossy(raw);
        if !SINCE_NEEDLES.iter().any(|n| line.contains(n)) {
            return false;
        }
        let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) else {
            return true;
        };
        if let Some(at) = compact_boundary(&rec) {
            out.boundaries += 1;
            out.boundary_at.push(at);
            return true;
        }
        if session.is_empty() || rec.get("sessionId").and_then(Value::as_str) != Some(session) {
            return true;
        }
        let reader = reader.get_or_insert_with(|| OwnerReader::new(knobs.global_dir));
        // A reply past a compaction boundary did not come before it.
        if out.boundaries == 0 {
            replies::observe(reader, &line, words);
        } else {
            words.extend(reader.word(&line));
        }
        let ts = ["timestamp", "ts", "created_at"]
            .iter()
            .find_map(|k| rec.get(*k).filter(|v| truthy(v)))
            .map(|v| py_str(Some(v), ""))
            .unwrap_or_default();
        let mut asst = Vec::new();
        let mut tools = Vec::new();
        collect_tail_from_record(&rec, &ts, tool_uses, next_tool_seq, &mut asst, &mut tools);
        out.newer_tail.extend(asst);
        out.newer_tail.extend(tools);
        true
    };

    let observed_buf: Vec<u8>;
    let (file_len, observed): (u64, &[u8]) = if let Some(ref tail) = tail_hit {
        let slice_off = (start - tail.file_start) as usize;
        (tail.size, &tail.as_slice()[slice_off..])
    } else {
        let mut fh = open_transcript(transcript).ok()?;
        let meta = fh.metadata().ok().filter(fs::Metadata::is_file)?;
        if (meta.dev(), meta.ino()) != (dev, ino) || meta.len() < msize { return None; }
        let file_len = meta.len();
        let length = file_len - start;
        if length > raw_ceiling { return None; }
        if length > max_scan {
            // Delta exceeds max_scan raw bytes: stream bounded lines so bulky file-history-snapshot
            // records are skipped without counting toward max_scan.
            if file_len == msize {
                return None;
            }
            let prefix_len = offset - start;
            if prefix_len > max_scan {
                return None;
            }
            let anchor_len = (msize - start) as usize;
            let mut anchor = vec![0u8; anchor_len];
            fh.seek(SeekFrom::Start(start)).ok()?;
            fh.read_exact(&mut anchor).ok()?;
            if !fleetd_infra::transcript::manifest_cut_matches(start, offset, &anchor, cursor.get("anchor").and_then(Value::as_str)) {
                return None;
            }
            drop(anchor);
            let aged = map_f64(manifest, "captured_at").is_some_and(|at| now - at > knobs.stale_manifest_s());
            let mut out = Since { aged, boundaries: 0, boundary_at: Vec::new(), newer_tail: Vec::new() };
            fh.seek(SeekFrom::Start(offset)).ok()?;
            let mut stream = BufReader::with_capacity(STALE_SCAN_BUF_BYTES, Read::by_ref(&mut fh).take(file_len - offset));
            let mut charged = prefix_len;
            let mut line_buf = Vec::new();
            let mut refusal_buf = Vec::new();
            let mut saw_refusal = false;
            loop {
                line_buf.clear();
                let n = stream.read_until(b'\n', &mut line_buf).ok()?;
                if n == 0 {
                    break;
                }
                if is_file_history_snapshot(&line_buf) {
                    if line_buf.capacity() > 256 * 1024 {
                        line_buf = Vec::new();
                    }
                    continue;
                }
                charged = charged.saturating_add(n as u64);
                if charged > max_scan {
                    return None;
                }
                if !line_buf.ends_with(b"\n") {
                    break;
                }
                let raw = &line_buf[..line_buf.len() - 1];
                if process_line(raw, &mut out, words, &mut reader, &mut tool_uses, &mut next_tool_seq) {
                    if raw.windows(b"PROVIDER-REFUSAL".len()).any(|w| w == b"PROVIDER-REFUSAL") {
                        saw_refusal = true;
                    }
                    refusal_buf.extend_from_slice(raw);
                    refusal_buf.push(b'\n');
                }
                if line_buf.capacity() > 256 * 1024 {
                    line_buf = Vec::new();
                }
            }
            if saw_refusal {
                withhold_refused(&String::from_utf8_lossy(&refusal_buf), &mut out.newer_tail);
            }
            return Some(out);
        }
        let mut buf = vec![0u8; length as usize];
        fh.seek(SeekFrom::Start(start)).ok()?;
        fh.read_exact(&mut buf).ok()?;
        observed_buf = buf;
        (file_len, &observed_buf)
    };
    let aged = file_len > msize && map_f64(manifest, "captured_at").is_some_and(|at| now - at > knobs.stale_manifest_s());
    let anchor = &observed[..(msize - start) as usize];
    if !fleetd_infra::transcript::manifest_cut_matches(start, offset, anchor, cursor.get("anchor").and_then(Value::as_str)) {
        return None;
    }
    let mut out = Since { aged, boundaries: 0, boundary_at: Vec::new(), newer_tail: Vec::new() };
    if file_len == msize {
        out.aged = false;
        return Some(out);
    }
    let end = observed.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
    let from = (offset - start) as usize;
    for raw in observed[from.min(end)..end].split(|b| *b == b'\n') {
        let _ = process_line(raw, &mut out, words, &mut reader, &mut tool_uses, &mut next_tool_seq);
    }
    withhold_refused(&String::from_utf8_lossy(&observed[from.min(end)..end]), &mut out.newer_tail);
    Some(out)
}

/// `_delivered_before_upgrade`: whether a pre-upgrade consumption record (`<epoch>:<attempt>`, no boundary count) already
/// delivered this fold. Never attach twice: an unreadable time, or an old key that is not the newest, counts as delivered.
fn delivered_before_upgrade(consumed: &Map<String, Value>, legacy: &str, boundary_at: &[Option<f64>]) -> bool {
    let seen: Vec<&str> = consumed.get("seen").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if !seen.contains(&legacy) || boundary_at.len() >= 2 {
        return false;
    }
    let Some(first) = boundary_at.first() else { return true };
    match (first, map_f64(consumed, "last_at")) {
        (Some(at), Some(last)) if seen.last() == Some(&legacy) => *at <= last,
        _ => true,
    }
}

/// One fold's carry for SessionStart(compact): the text, and the consumption its answer settles.
#[derive(Debug, Default)]
pub struct FoldCarry {
    pub text: String,
    pub consume: Option<ValidatedEffect>,
    /// The `powercompact_score` effect every fold's answer stages (super::score): its one terminal row, once it has left.
    pub score: Option<ValidatedEffect>,
    /// The `powercompact_rules` effect every power-compact start's answer stages where a state root is bound: this
    /// start's own rules restore and recovery pointer, written to the fold fallback once the answer has left.
    pub rules_file: Option<ValidatedEffect>,
}

fn fab_home_from_env(environ: &BTreeMap<String, String>, global_dir: &Path) -> PathBuf {
    fleetd_infra::fabhome::fab_home_in(&|k| environ.get(k).cloned()).unwrap_or_else(|| global_dir.to_path_buf())
}

/// `for_hook`'s carry arm for a power-compact seat (`_fold_carry` then the recovery pointer): the fold's own manifest when the PreCompact record vouches for it, an out-of-date one under its age banner, else the INCOMPLETE banner ahead of this start's own notes, each under `head` ([`standing_head`]).
///
/// `beside` is what the same answer's other notes take (the session-start line and its separator): the WHOLE answer
/// stays inside the seat's inline cap, because Claude Code files any hook context over 10,000 characters away and
/// shows a 2 KB preview. The owner words take the room first, then the recovery pointer, then the pinned rules (or
/// the "[fleet rules]" stub), then DELEGATED RESULTS trimmed to what is left, its own omitted line naming the rest
/// and the recheck route. The PRACTICES, and the rules when they did not fit, are staged for the seat's first
/// prompt answer, in addition (crate::powercompact::practices). Cap for the open P0/P1 rows block inside a
/// power-compact fold carry when `inline_max_bytes` is bounded: keeps top urgent rows verbatim with an overflow
/// pointer without starving owner words, rules, or delegated results.
const ROWS_CARRY_MAX_BYTES: usize = 2048;

#[allow(clippy::too_many_arguments)]
pub fn fold_carry(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    caller: &super::CallerSeat,
    head: &str,
    chat_dir: Option<&Path>,
    fab_home: Option<&Path>,
    lane: Option<&crate::pinnedlane::PinnedSource>,
    state_root: Option<&Path>,
    beside: usize,
    asked_at: Option<f64>,
    open_rows: &[Value],
    page: Option<&str>,
) -> Result<Option<FoldCarry>, String> {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    let (session, transcript) = (text("session_id"), text("transcript_path"));
    let mut knobs = Knobs::new(global_dir, settings);
    if let Some(root) = state_root {
        knobs = knobs.with_state_root(root);
    }
    let seat = match caller {
        super::CallerSeat::Seat(seat) => seat.as_deref(),
        super::CallerSeat::Mismatch { seat } => Some(seat.as_str()),
    };
    if text("source") != "compact" || session.is_empty() || !transcript.ends_with(".jsonl") || !knobs.enabled(environ, seat) {
        return Ok(None);
    }
    // The rules and practices room this seat's memory profile sets, if one does.
    let laid = fleetd_seats::profiles::laid(settings, state_root, global_dir, seat);
    let settings = laid.as_ref().unwrap_or(settings);
    let rules_generation = fallback::rules_generation();
    let no_rules = fleetd_infra::seatkeeps::of_value(settings.get(fleetd_infra::seatkeeps::KEY), seat).is_some_and(|kept| !kept.contains("rules"));
    let rules = match lane.filter(|_| !no_rules) {
        Some(lane) => lane.rules_restore(payload, laid.as_ref())?,
        None => String::new(),
    };
    let whole_at = state_root.map(|root| fallback::folder(root).join(format!("{session}.txt")));
    let practices = match caller {
        super::CallerSeat::Seat(Some(s)) if !s.trim().is_empty() => {
            let log = crate::settle::firelog::log_path(global_dir, settings, None, Some(s.as_str()));
            practices::restore(settings, &log, lane, payload, now(), whole_at.as_deref())
        }
        _ => practices::Practices::default(),
    };
    // His grants and standing rules (`head`, [`standing_head`]) head this answer, unless the plugin's message of this
    // compaction holds an owner word: the carry file it typed from opens with the head and the seat's SETTLED list
    // (`fallback::HeadTurn::head`), and its words stand under them, so both went in whole. A message with none of them
    // (no file, no room, a cut before the first word) proves nothing.
    let plugin_carried = inline_carry(global_dir, session, now()).is_some_and(|carry| carry.inline > 0);
    let head = if plugin_carried { "" } else { head };
    // What the seat settled with the owner (fleetd_seats::settled), measured as its best (fleetd_seats::best), and its
    // keeper's REALM TURNINGS page: in this answer when the owner's words leave room, else one line per omitted part naming
    // the command or file and the omitted parts whole in the first prompt's answer. When the carry plugin already carried
    // the file inline (`plugin_carried`), SETTLED already rode its opening head so it is not duplicated here.
    let (best_part, settled_part, turnings_part) = match caller {
        super::CallerSeat::Seat(Some(s)) => (
            best_ever(global_dir, state_root, settings, s),
            if plugin_carried { String::new() } else { settled(global_dir, state_root, settings, s) },
            fleetd_seats::turnings::carried(global_dir, state_root.unwrap_or(global_dir), s, settings.get(fleetd_seats::fold::JOURNAL_DIRS_SETTING)),
        ),
        _ => (String::new(), String::new(), String::new()),
    };
    let best = join_blocks([settled_part.as_str(), best_part.as_str(), turnings_part.as_str()]);
    let best_at_text = pages_pointer(&best);
    let best_at = best_at_text.as_str();
    let owner_named = super::skills::owner_named_skills_for_session(global_dir, settings, session);
    let skills_scan = super::skills::scan_claude_for_carry(global_dir, settings, transcript, &[]);
    let skills = skills_scan.format_for_owner_named(global_dir, &owner_named);
    let rules_file = |first_turn: &str| {
        state_root.and_then(|_| {
            ValidatedEffect::from_value(&json!({
                "op": RULES_FILE,
                "args": {
                    "session": session,
                    "rules": join_blocks([rules.as_str(), best.as_str(), practices.whole.as_str()]),
                    "generation": rules_generation,
                    "first_turn": first_turn,
                },
            }))
            .ok()
        })
    };
    // Page one of the constitution, which the compaction dropped: whole in this answer when it has the room, else the seat's
    // next prompt answer after the first-turn message. Owner words give up nothing for it.
    let page = page.unwrap_or_default();
    let resolved_chat = chat_dir.map(Path::to_path_buf).unwrap_or_else(|| crate::facts::call_chat_dir(environ, None, settings, global_dir));
    let resolved_fab = fab_home.map(Path::to_path_buf).unwrap_or_else(|| fab_home_from_env(environ, global_dir));
    let delegated_budget = knobs.delegated_results_bytes();
    let mut delegated_proj = if matches!(caller, super::CallerSeat::Mismatch { .. }) || delegated_budget == 0 {
        None
    } else {
        seat.filter(|s| !s.trim().is_empty()).and_then(|s| {
            super::delegated::collect_for_seat(global_dir, &resolved_chat, &resolved_fab, settings, environ, payload, s, open_rows)
        })
    };
    let family = environ
        .get("FLEET_AGENT_HARNESS")
        .map(|f| f.trim().to_ascii_lowercase())
        .filter(|f| matches!(f.as_str(), "claude" | "codex" | "pi" | "devin"))
        .unwrap_or_else(|| "claude".to_string());
    let asked_at = asked_at.filter(|at| at.is_finite() && *at > 0.0).unwrap_or_else(now);
    let fold = |epoch: &str, witness: &str, manifest: Option<&Map<String, Value>>, delivered: &str, overflow: Option<&Path>, status: &str, reason: &str| {
        let fold = score::Fold { session, seat: seat.unwrap_or(""), family: &family, epoch, witness, transcript, asked_at, global_dir, settings };
        score::effect(&fold, manifest, delivered, overflow, status, reason)
    };
    let recovery = recovery_line(session);
    // The answer's room is the seat's inline cap less what its other notes take (0: uncapped, everything inline).
    let room = match knobs.inline_max_bytes(seat) {
        0 => 0,
        cap => cap.saturating_sub(beside).max(1),
    };
    // DELEGATED RESULTS under their own budget, collected once and rendered in memory: they yield first,
    // so the owner words' room keeps back only the room the one line naming them needs.
    let delegated = delegated_proj.as_mut().and_then(|p| p.render(delegated_budget));
    let rules_at = match &whole_at {
        Some(file) if !rules.is_empty() => format!(
            "[fleet rules] The pinned rules did not fit beside the owner's words in this answer; your first prompt's answer carries them whole, and they are verbatim at {}.",
            file.display()
        ),
        _ => String::new(),
    };
    let part = |p: &str| if p.is_empty() { 0usize } else { p.len() + 2 };
    let rows_seat = match caller {
        super::CallerSeat::Seat(Some(s)) => Some(s.as_str()),
        _ => None,
    };
    let has_rows = rows_seat.is_some_and(|s| fleetd_seats::openrows::has_p0_p1(open_rows, s));
    let render_rows = |cap: usize| -> String {
        match rows_seat {
            Some(s) if has_rows => fleetd_seats::openrows::p0_p1_block_within(open_rows, s, cap),
            _ => String::new(),
        }
    };
    let rows_reserve = if room == 0 || !has_rows {
        0
    } else {
        let sample_len = render_rows(ROWS_CARRY_MAX_BYTES).len();
        if sample_len == 0 { 0 } else { (sample_len + 2).min((room / 4).min(1024)) }
    };
    let skills_reserve = if room == 0 || part(&skills).saturating_mul(4) <= room { part(&skills) } else { 0 };
    let (grants_head, rules_head) = split_head(head);
    let base_reserve = part(&recovery) + part(&rules_at) + part(best_at) + skills_reserve + rows_reserve + part(grants_head) + if delegated.is_some() { DELEGATED_POINTER_RESERVE } else { 0 };
    let room_left = |used: usize| (room != 0).then(|| room as i64 - used as i64);
    let delegated_in = |proj: &mut Option<super::delegated::Projection>, used: usize| {
        delegated_within(delegated.clone(), room_left(used), |budget| {
            proj.as_mut().and_then(|p| p.render(budget.min(delegated_budget)))
        })
    };
    let fit_rows_tail = |body: &mut String, reserve_tail: usize| {
        if !has_rows {
            return;
        }
        let block = if room == 0 {
            render_rows(0)
        } else {
            let left = (room as i64 - body.len() as i64 - 2 - reserve_tail as i64).max(0) as usize;
            if left == 0 { String::new() } else { render_rows(left.min(ROWS_CARRY_MAX_BYTES)) }
        };
        if !block.is_empty() {
            if body.is_empty() {
                *body = block;
            } else {
                body.push_str("\n\n");
                body.push_str(&block);
            }
        }
    };
    let banner = |proj: &mut Option<super::delegated::Projection>, reason: &str, epoch: &str, witness: &str| {
        let b = match reason {
            "missing-precompact-witness" | "missing-transcript-position" => format!("[fleet power-compact INCOMPLETE: {reason}]"),
            _ => render::incomplete_banner(reason, session),
        };
        let score = fold(epoch, witness, None, &b, None, "incomplete", reason);
        let mut body = join_blocks([head, b.as_str(), best.as_str(), skills.as_str(), rules.as_str(), recovery.as_str()]);
        fit_rows_tail(&mut body, if delegated.is_some() { DELEGATED_POINTER_RESERVE } else { 0 });
        if let Some(del) = delegated_in(proj, body.len()) { body = format!("{body}\n\n{del}"); }
        Some(FoldCarry { text: body, consume: None, score, rules_file: rules_file(&super::in_turns(&practices.inline, page)) })
    };
    // A signed caller whose key is enrolled under another session carries nothing, and scores no fold of a seat it is
    // not: its proved binding disagrees.
    if matches!(caller, super::CallerSeat::Mismatch { .. }) {
        return Ok(banner(&mut delegated_proj, "caller-session-mismatch", "", "").map(|f| FoldCarry { score: None, ..f }));
    }
    let store = cached_resumeturn(global_dir);
    let key = resume_key(global_dir, store.as_deref().and_then(Value::as_object), seat, session);
    let pre = store.as_deref().and_then(|s| s.get(&key)).and_then(|e| e.get("precompact")).and_then(Value::as_object);
    let Some(pre) = pre.filter(|p| {
        p.get("session").and_then(Value::as_str) == Some(session) && p.get("carry_attempt").is_some_and(truthy)
    }) else {
        return Ok(banner(&mut delegated_proj, "missing-precompact-witness", "", ""));
    };
    let (epoch, attempt) = (py_str(pre.get("at"), ""), py_str(pre.get("carry_attempt"), ""));
    let Some(len) = map_u64(pre, "transcript_len").filter(|_| map_u64(pre, "transcript_ino").is_some() && map_u64(pre, "transcript_dev").is_some()) else {
        return Ok(banner(&mut delegated_proj, "missing-transcript-position", &epoch, ""));
    };
    let (avail_for_carry_and_rules, carry_cap) = if room == 0 {
        (0, 0)
    } else if rules_head.is_empty() {
        let cap = if base_reserve < room { room - base_reserve } else { room };
        (cap, cap)
    } else {
        let avail = if base_reserve < room { room - base_reserve } else { room };
        // OWNER WORDS come first, newest first, up to half of what is left (or more when rules need less than half).
        let rules_reserve = part(rules_head).min(avail / 2);
        (avail, avail.saturating_sub(rules_reserve).max(1))
    };
    let witness = witness_sha(session, &epoch, &attempt, len);
    // The response that holds the generation: this one answer, never its logical call (two answers to one attempt are
    // two holders, and the one that fails to send releases only its own hold).
    let holder = random_hex16();
    Ok(match prepare_attach(&knobs, session, &epoch, &attempt, &witness, seat.unwrap_or(""), carry_cap, avail_for_carry_and_rules, transcript, &holder) {
        Attach::Carried { block, consume, manifest, reason, overflow } => {
            let status = if reason == "verified" { "ok" } else { "stale" };
            let score = fold(&epoch, &witness, Some(&manifest), &block, Some(&overflow), status, reason);
            // prepare_attach carries only the caller seat's own manifest (seat_ok), so DELEGATED RESULTS were rendered
            // for that seat above.
            let text = if room == 0 || rules_head.is_empty() || part(rules_head) + block.len() <= avail_for_carry_and_rules {
                join_blocks([head, block.as_str()])
            } else {
                let rules_avail = avail_for_carry_and_rules.saturating_sub(block.len() + 2);
                let rules_path = rules_file_for_cut(global_dir, session, &overflow, head, &block);
                let fitted_rules = fit_standing_rules(rules_head, rules_avail, &rules_path);
                join_blocks([grants_head, block.as_str(), fitted_rules.as_str()])
            };
            let mut available = room as i64 - text.len() as i64;
            let fit = |p: &str, available: &mut i64| -> String {
                let size = part(p) as i64;
                if room != 0 && size > *available { return String::new(); }
                *available -= size;
                p.to_string()
            };
            let pointer = fit(&recovery, &mut available);
            let stub = fit(&rules_at, &mut available);
            let best_stub = fit(best_at, &mut available);
            // Include any lineage-merged owner-named skills carried in the manifest when room allows (falling back to
            // the already-reserved `skills` line so tight caps never drop SKILLS).
            let manifest_named = super::skills::extract_owner_named_from_manifest(global_dir, &manifest);
            let skills_candidate = if manifest_named.iter().any(|s| !owner_named.contains(s)) {
                let mut merged = owner_named.clone();
                for s in manifest_named {
                    if !merged.contains(&s) {
                        merged.push(s);
                    }
                }
                let richer = skills_scan.format_for_owner_named(global_dir, &merged);
                if room == 0 || part(&richer) as i64 <= available { richer } else { skills.clone() }
            } else {
                skills.clone()
            };
            let skills_here = fit(&skills_candidate, &mut available);
            let del_reserve = if delegated.is_some() { DELEGATED_POINTER_RESERVE as i64 } else { 0 };
            let rows_block = if !has_rows {
                String::new()
            } else if room == 0 {
                render_rows(0)
            } else {
                let left = (available - del_reserve - 2).max(0) as usize;
                let capped = left.min(ROWS_CARRY_MAX_BYTES);
                if capped == 0 {
                    String::new()
                } else {
                    let b = render_rows(capped);
                    if !b.is_empty() {
                        available -= part(&b) as i64;
                    }
                    b
                }
            };
            available += part(&best_stub) as i64;
            let page_parts: [&str; 3] = [settled_part.as_str(), best_part.as_str(), turnings_part.as_str()];
            let page_ptrs: [String; 3] = page_parts.map(pages_pointer);
            let mut pages_in = Vec::new();
            let mut pages_out = Vec::new();
            for i in 0..page_parts.len() {
                if page_parts[i].is_empty() {
                    continue;
                }
                let tail_ptrs: usize = page_ptrs[i + 1..].iter().map(|p| part(p)).sum();
                if room == 0 || (part(page_parts[i]) + tail_ptrs) as i64 <= available {
                    pages_in.push(fit(page_parts[i], &mut available));
                } else {
                    let p = fit(&page_ptrs[i], &mut available);
                    if !p.is_empty() {
                        pages_in.push(p);
                    }
                    pages_out.push(page_parts[i]);
                }
            }
            let best_here = join_blocks(pages_in.iter().map(String::as_str));
            let best_deferred = join_blocks(pages_out);
            available += part(&stub) as i64;
            let restored = match fit(&rules, &mut available) {
                r if r.is_empty() => { available -= part(&stub) as i64; stub }
                r => r,
            };
            let first_turn = join_blocks([
                if restored == rules { "" } else { rules.as_str() },
                best_deferred.as_str(),
                practices.inline.as_str(),
            ]);
            let del = delegated_in(&mut delegated_proj, (room as i64 - available).max(0) as usize).unwrap_or_default();
            available -= part(&del) as i64;
            let inline_page = fit(page, &mut available);
            if !inline_page.is_empty() {
                crate::sessionstart::say_page(global_dir, session, &epoch);
            }
            let first_turn = if inline_page.is_empty() { super::in_turns(&first_turn, page) } else { first_turn };
            let text = join_blocks([text.as_str(), best_here.as_str(), skills_here.as_str(), rows_block.as_str(), del.as_str(), restored.as_str(), pointer.as_str(), inline_page.as_str()]);
            Some(FoldCarry {
                text,
                consume: ValidatedEffect::from_value(&json!({"op": CONSUME, "args": consume})).ok(),
                score,
                rules_file: rules_file(&first_turn),
            })
        }
            // The same fold asked again: its first answer carried and scored it; this start still answers its own rules
        // restore and recovery pointer and the head where the plugin did not carry it.
        Attach::Deduped => {
            let mut body = join_blocks([head, best.as_str(), skills.as_str(), rules.as_str(), recovery.as_str()]);
            fit_rows_tail(&mut body, 0);
            Some(FoldCarry {
                text: body,
                consume: None,
                score: None,
                rules_file: rules_file(&if crate::sessionstart::page_said(global_dir, session, &epoch) {
                    practices.inline.clone()
                } else {
                    super::in_turns(&practices.inline, page)
                }),
            })
        }
        Attach::Incomplete(reason) => banner(&mut delegated_proj, &reason, &epoch, &witness),
    })
}

/// Splits a standing head (`STANDING GRANTS` then `HIS STANDING RULES`) into `(grants, rules)` so a tight room can
/// keep `STANDING GRANTS` intact while giving `OWNER WORDS` precedence over `HIS STANDING RULES`.
pub(super) fn split_head(head: &str) -> (&str, &str) {
    let title = fleetd_store::grants::RULES_TITLE;
    if head.starts_with(title) {
        return ("", head);
    }
    let sep = format!("\n\n{title}");
    match head.find(&sep) {
        Some(at) => (&head[..at], &head[at + 2..]),
        None => (head, ""),
    }
}

/// Splits a fallback carry head (`STANDING GRANTS`, `HIS STANDING RULES`, `SETTLED WITH THE OWNER`) into its three parts.
pub(super) fn split_head_with_settled(head: &str) -> (&str, &str, &str) {
    let (grants, rest) = split_head(head);
    if rest.is_empty() {
        return (grants, "", "");
    }
    let settled_sep = format!("\n\n{}", fleetd_seats::settled::HEAD_PREFIX);
    match rest.find(&settled_sep) {
        Some(at) => (grants, &rest[..at], &rest[at + 2..]),
        None => (grants, rest, ""),
    }
}

/// Fits `HIS STANDING RULES` line-by-line inside `max_bytes`, naming omitted rules with `file` when cut.
pub(super) fn fit_standing_rules(rules: &str, max_bytes: usize, file: &Path) -> String {
    if rules.is_empty() || rules.len() <= max_bytes {
        return rules.to_string();
    }
    let mut iter = rules.lines();
    let Some(title) = iter.next() else { return String::new() };
    let lines: Vec<&str> = iter.collect();
    let total = lines.len();
    let at = file.display();
    let cut_note = |kept: usize| {
        format!("  ... (HIS STANDING RULES cut: {kept}/{total} shown; {} more standing rule(s) verbatim at {at})", total - kept)
    };
    let mut kept: Vec<&str> = Vec::new();
    let mut used = title.len();
    for line in &lines {
        let next = kept.len() + 1;
        let note_len = if next < total { cut_note(next).len() + 1 } else { 0 };
        if used + 1 + line.len() + note_len > max_bytes {
            break;
        }
        kept.push(line);
        used += 1 + line.len();
    }
    if !kept.is_empty() {
        let mut out = Vec::with_capacity(kept.len() + 2);
        out.push(title.to_string());
        out.extend(kept.iter().map(|s| (*s).to_string()));
        if kept.len() < total {
            out.push(cut_note(kept.len()));
        }
        return out.join("\n");
    }
    let ptr = format!("HIS STANDING RULES: ({total} standing rule(s) cut to keep owner words inline; verbatim at {at})");
    if ptr.len() <= max_bytes { ptr } else { String::new() }
}

fn rules_file_for_cut(global_dir: &Path, session: &str, overflow: &Path, head: &str, block: &str) -> std::path::PathBuf {
    let fallback = super::fallback::carry_path(global_dir, session);
    if read_regular(&fallback).ok().is_some_and(|b| String::from_utf8_lossy(&b).contains(fleetd_store::grants::RULES_TITLE)) {
        return fallback;
    }
    match read_regular(overflow).ok().map(|b| String::from_utf8_lossy(&b).into_owned()) {
        Some(text) if text.contains(fleetd_store::grants::RULES_TITLE) => {}
        Some(text) => { let _ = super::write_text(overflow, &join_blocks([head, text.as_str()])); }
        None => { let _ = super::write_text(overflow, &join_blocks([head, block])); }
    }
    overflow.to_path_buf()
}

/// The head of every carry: the STANDING GRANTS card of `seat`, then HIS STANDING RULES for it (fleetd_store::grants), from the
/// settings and his record as they stand now. "" when it has neither. The one writer of both: the carry file, the
/// compaction answer, a first turn and a fold seed.
pub fn standing_head(global_dir: &Path, state_root: Option<&Path>, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> String {
    let settings = &crate::facts::seat::live_carry_settings(global_dir, settings);
    let grants = fleetd_store::grants::card(global_dir, settings, seat);
    join_blocks([grants.as_str(), standing_rules(global_dir, state_root, settings, seat).as_str()])
}

/// HIS STANDING RULES for `seat`, by its own word, its family's, its tier's or `*`'s. No word, no record read.
fn standing_rules(global_dir: &Path, state_root: Option<&Path>, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> String {
    let used = settings.get(fleetd_store::grants::RULES_SETTING).and_then(Value::as_array).is_some_and(|w| !w.is_empty());
    let Some(seat) = seat.map(str::trim).filter(|s| used && !s.is_empty()) else { return String::new() };
    let named = fleetd_seats::profiles::named(settings, state_root, global_dir, seat);
    fleetd_store::grants::rules(global_dir, settings, named.who())
}

/// `seat`'s BEST EVER list off its record (fleetd_seats::best), "" when it wrote none.
pub(crate) fn best_ever(global_dir: &Path, state_root: Option<&Path>, _settings: &BTreeMap<String, Value>, seat: &str) -> String {
    fleetd_seats::best::carried(global_dir, state_root.unwrap_or(global_dir), seat)
}

/// `seat`'s SETTLED list off its record (fleetd_seats::settled), "" when it wrote none.
pub(crate) fn settled(global_dir: &Path, state_root: Option<&Path>, _settings: &BTreeMap<String, Value>, seat: &str) -> String {
    fleetd_seats::settled::carried(global_dir, state_root.unwrap_or(global_dir), seat)
}

/// What a seat's record carries beside its owner's words (SETTLED, BEST EVER, then its keeper's REALM TURNINGS page),
/// each whole or not at all: the one block every carry arm fits, or names in [`pages_pointer`] and gives whole in the
/// next prompt.
pub(crate) fn seat_pages(global_dir: &Path, state_root: Option<&Path>, settings: &BTreeMap<String, Value>, seat: &str) -> String {
    let page = fleetd_seats::turnings::carried(global_dir, state_root.unwrap_or(global_dir), seat, settings.get(fleetd_seats::fold::JOURNAL_DIRS_SETTING));
    join_blocks([
        settled(global_dir, state_root, settings, seat).as_str(),
        best_ever(global_dir, state_root, settings, seat).as_str(),
        page.as_str(),
    ])
}

/// The lines that stand for [`seat_pages`] where the answer has no room for it: one per part it holds, none for an empty one.
pub(crate) fn pages_pointer(block: &str) -> String {
    let settled = fleetd_seats::settled::pointer(block);
    let best = fleetd_seats::best::pointer(block);
    join_lines([settled, best, fleetd_seats::turnings::pointer(block).as_str()])
}

fn join_lines<'a>(parts: impl IntoIterator<Item = &'a str>) -> String { parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n") }

/// Room kept back from the owner words for the one line that names DELEGATED RESULTS when none of them fit
/// ("DELEGATED RESULTS: <n> omitted; recheck: fleet chat pending, fab task list, fab status", its separator counted).
const DELEGATED_POINTER_RESERVE: usize = 128;

/// DELEGATED RESULTS inside the `left` bytes an answer has (its "\n\n" counted; None: uncapped): `full` under its own
/// budget when it fits, else `again` rendered to the room left, whose omitted line names the rest and its recheck route,
/// else nothing.
pub(crate) fn delegated_within(full: Option<String>, left: Option<i64>, mut again: impl FnMut(usize) -> Option<String>) -> Option<String> {
    let full = full?;
    let Some(left) = left else { return Some(full) };
    if full.len() as i64 + 2 <= left {
        return Some(full);
    }
    let room = usize::try_from(left - 2).ok().filter(|r| *r > 0)?;
    again(room).filter(|d| d.len() <= room)
}

enum Attach {
    Carried { block: String, consume: Value, manifest: Map<String, Value>, reason: &'static str, overflow: std::path::PathBuf },
    Deduped,
    Incomplete(String),
}

/// `prepare_attach`: verify generation, witness, seat, dedupe and currency WITHOUT consuming. An out-of-date manifest (an
/// earlier generation vouched by its own witness, or overtaken by its age or a later compaction) is carried under its
/// age banner, never dropped; another session's, another seat's or one failing its own witness is not carried.
#[allow(clippy::too_many_arguments)]
fn prepare_attach(knobs: &Knobs<'_>, session: &str, epoch: &str, attempt: &str, witness: &str, seat: &str, inline: usize, max_inline: usize, transcript: &str, holder: &str) -> Attach {
    let global_dir = knobs.global_dir;
    let incomplete = |r: &str| Attach::Incomplete(r.to_string());
    let bytes = match read_regular(&manifest_path(global_dir, session)) {
        Ok(b) => b,
        Err(_) => return incomplete("missing-manifest"),
    };
    let Ok(Value::Object(mut manifest)) = fleetd_infra::json::decode::<Value>(&bytes) else { return incomplete("unreadable-manifest") };
    if manifest.get("session_id").and_then(Value::as_str) != Some(session) {
        return incomplete("wrong-generation");
    }
    let (m_epoch, m_attempt) = (py_str(manifest.get("compact_epoch"), "None"), py_str(manifest.get("carry_attempt"), "None"));
    let same_generation = m_epoch == epoch && m_attempt == attempt;
    // A manifest written before a rename says the old name; the rename lineage says it is this seat.
    let written_as = manifest.get("seat").and_then(Value::as_str).unwrap_or("");
    let seat_ok = written_as == seat
        || crate::facts::seat_names(global_dir, &global_dir.join("fleetd-front"), Some(seat)).iter().any(|name| name.eq_ignore_ascii_case(written_as));
    if same_generation {
        if !seat_ok { return incomplete("seat-mismatch"); }
        if witness.is_empty() || manifest.get("witness_sha").and_then(Value::as_str) != Some(witness) {
            return incomplete("witness-sha-mismatch");
        }
    } else {
        let Some(msize) = map_u64(&manifest, "transcript_size").filter(|_| seat_ok) else {
            return incomplete("wrong-generation");
        };
        if manifest.get("witness_sha").and_then(Value::as_str) != Some(witness_sha(session, &m_epoch, &m_attempt, msize).as_str()) {
            return incomplete("wrong-generation");
        }
    }
    let now = now();
    // Oldest first, as the transcript pass reads them.
    let mut words: Vec<OwnerWord> = manifest.get("owner_words").and_then(Value::as_array).into_iter().flatten().filter_map(OwnerWord::of_row).collect();
    words.reverse();
    let Some(found) = since(knobs, &manifest, transcript, now, &mut words) else {
        return incomplete(if same_generation { "stale-manifest" } else { "wrong-generation" });
    };
    let reason = if !same_generation {
        "wrong-generation"
    } else if found.aged || found.boundaries >= 2 {
        "stale-manifest"
    } else {
        "verified"
    };
    let key = format!("{epoch}:{attempt}:b{}", found.boundaries);
    if !reserve(global_dir, session, &key, &format!("{epoch}:{attempt}"), &found.boundary_at, holder, now) {
        return Attach::Deduped;
    }
    // The manifest's words and those typed since, newest first, each once; also refresh
    // owner-words.jsonl lineage so console or other-session owner words arriving between
    // PreCompact (especially precomputed compaction) and SessionStart(compact) are carried.
    let mut words = owners::distinct(words);
    words.reverse();
    let written_as = manifest.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty() && !(seat_ok && !seat.is_empty()));
    let resolved_seat = written_as.unwrap_or(seat).to_owned();
    let words = super::lineage::across_sessions(
        global_dir,
        knobs.settings,
        (!resolved_seat.is_empty()).then_some(resolved_seat.as_str()),
        session,
        words,
        now,
        true,
    )
    .words;
    if !found.newer_tail.is_empty() {
        let mut tail: Vec<Value> = manifest.get("recent_tail").and_then(Value::as_array).cloned().unwrap_or_default();
        tail.extend(found.newer_tail);
        if tail.len() > 200 {
            tail.drain(..tail.len() - 200);
        }
        manifest.insert("recent_tail".into(), Value::Array(tail));
    }
    // Live withdrawal substitution: any statement withdrawn before or after PreCompact is replaced with [WITHDRAWN].
    let withdrawn = condense::active_withdrawals(global_dir, knobs.settings);
    let words = condense::substitute_withdrawn_owner_words(&words, &withdrawn);
    if let Some(tail) = manifest.get("recent_tail").and_then(Value::as_array) {
        let updated_tail = condense::substitute_withdrawn_tail(tail, &withdrawn);
        manifest.insert("recent_tail".into(), Value::Array(updated_tail));
    }
    if let Some(relayed) = manifest.get("relayed_directives").and_then(Value::as_array) {
        let updated_relayed = condense::substitute_withdrawn_relayed(relayed, &withdrawn);
        manifest.insert("relayed_directives".into(), Value::Array(updated_relayed));
    }
    manifest.insert("owner_words".into(), Value::Array(words.iter().map(OwnerWord::to_json).collect()));
    let banner = (reason != "verified").then(|| render::stale_banner(manifest.get("captured_at").and_then(Value::as_f64), reason, now));
    let mut cap = inline;
    if let Some(b) = banner.as_ref().filter(|_| cap > 0) {
        cap = cap.saturating_sub(b.len() + 1).max(1);
    }
    let overflow = overflow_path(global_dir, session, epoch, attempt);
    let budgets = (knobs.carry_max_bytes(Some(&resolved_seat)), Some(knobs.tail_max_bytes(Some(&resolved_seat))), Some(cap));
    let frame = knobs.selfcheck_frame_text();
    let mut shown = words;
    replies::newest_only(&mut shown, knobs.reply_marks());
    let inline_row = inline_carry(global_dir, session, now);
    let (mut block, missing) = render_manifest(&manifest, &shown, budgets, Some(&overflow), frame.as_deref(), inline_row.as_ref());
    if missing == shown.len() && !shown.is_empty() && cap > 0 && max_inline > cap {
        let wide_cap = max_inline.saturating_sub(banner.as_ref().map_or(0, |b| b.len() + 1)).max(cap);
        let wide_budgets = (budgets.0, budgets.1, Some(wide_cap));
        (block, _) = render_manifest(&manifest, &shown, wide_budgets, Some(&overflow), frame.as_deref(), inline_row.as_ref());
    }
    let block = match banner {
        Some(b) => format!("{b}\n{block}"),
        None => block,
    };
    Attach::Carried { block, consume: json!({"session": session, "key": key, "holder": holder}), manifest, reason, overflow }
}

pub const PLUGIN_ROW_FRESH_S: f64 = 120.0;

/// `inline_carry`: what the carry plugin's message in this compaction holds of the owner's words, from the plugin's own
/// record; None when no record is known to be this compaction's (absent, another session's, older than
/// [`PLUGIN_ROW_FRESH_S`], or without the counts).
pub fn inline_carry(global_dir: &Path, session: &str, now: f64) -> Option<render::InlineCarry> {
    let path = store_dir(global_dir).join(format!("{}.carry.plugin.json", safe_name(session)));
    let row = read_regular(&path).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())?.as_object()?.clone();
    if row.get("session").and_then(Value::as_str) != Some(session) {
        return None;
    }
    let at = row.get("at").and_then(Value::as_f64)?;
    let inline = row.get("owner_words_inline").and_then(Value::as_i64)?;
    if inline < 0 {
        return None;
    }
    let age = now - at / 1000.0;
    if !(-5.0..=PLUGIN_ROW_FRESH_S).contains(&age) {
        return None;
    }
    let oldest = row.get("owner_inline_oldest").and_then(Value::as_str).unwrap_or("");
    let newest = row.get("owner_inline_newest").and_then(Value::as_str).unwrap_or("");
    if inline > 0 && (oldest.is_empty() || newest.is_empty()) {
        return None;
    }
    Some(render::InlineCarry {
        inline: inline as usize,
        oldest: oldest.to_string(),
        newest: newest.to_string(),
        path: row.get("path").and_then(Value::as_str).unwrap_or("").to_string(),
    })
}

/// How long one answer holds the fold generation it carries before another start may carry it: past the longest
/// SessionStart answer (its deadline is seconds), so only an answer that never settled lets it lapse.
pub const RESERVE_S: f64 = 120.0;
const RESERVE_WAIT: Duration = Duration::from_secs(2);

fn read_doc(path: &Path) -> Map<String, Value> {
    read_regular(path).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// The session's carry lock (`<session>.consumed.json.lock`): consumption, reservation and release are one critical section.
fn carry_lock(global_dir: &Path, session: &str) -> Option<LockGuard> {
    let mut lock = consumed_path(global_dir, session).into_os_string();
    lock.push(".lock");
    fs::create_dir_all(store_dir(global_dir)).ok()?;
    LockGuard::exclusive_until(Path::new(&lock), Instant::now() + RESERVE_WAIT, Duration::from_millis(5)).ok()
}

/// Whether `holder` may carry generation `key`, reserving it when so. EXACTLY ONE DELIVERY PER GENERATION, AS FAR AS THE
/// FRONT KNOWS: under the session's carry lock, a generation already consumed (or delivered under its pre-upgrade key) is
/// refused, and one another answer holds is refused until that answer settles: delivered, it is consumed
/// ([`settle_consume`]); not delivered, it is released ([`release`]) so a retry carries it. An answer that never settles
/// (the client gone, its settlement evicted) holds it [`RESERVE_S`]. A lock that cannot be taken carries (fail-open: a
/// fold may then reach two overlapping starts, never none).
fn reserve(global_dir: &Path, session: &str, key: &str, legacy: &str, boundary_at: &[Option<f64>], holder: &str, now: f64) -> bool {
    let guard = carry_lock(global_dir, session);
    let consumed = read_doc(&consumed_path(global_dir, session));
    let seen = consumed.get("seen").and_then(Value::as_array).is_some_and(|s| s.iter().any(|k| k.as_str() == Some(key)));
    if seen || delivered_before_upgrade(&consumed, legacy, boundary_at) {
        return false;
    }
    let Some(_held) = guard else { return true };
    let path = reserved_path(global_dir, session);
    let held = read_doc(&path);
    let other = held.get("key").and_then(Value::as_str) == Some(key)
        && held.get("holder").and_then(Value::as_str).is_some_and(|h| h != holder)
        && held.get("at").and_then(Value::as_f64).is_some_and(|at| now - at < RESERVE_S);
    if other {
        return false;
    }
    write_pyjson_line(&path, &json!({"key": key, "holder": holder, "at": now}), None);
    true
}

/// Drop `holder`'s reservation of `key`, under the carry lock already held.
fn unreserve(global_dir: &Path, session: &str, key: &str, holder: &str) {
    let path = reserved_path(global_dir, session);
    let held = read_doc(&path);
    if held.get("key").and_then(Value::as_str) == Some(key) && held.get("holder").and_then(Value::as_str) == Some(holder) {
        let _ = fs::remove_file(&path);
    }
}

/// A carried fold's answer that did not reach the seat: its generation is released for the next start.
pub fn release(global_dir: &Path, effect: &ValidatedEffect) {
    let text = |k: &str| effect.args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(session), Some(key), Some(holder)) = (text("session"), text("key"), text("holder")) else { return };
    let Some(_held) = carry_lock(global_dir, session) else { return };
    unreserve(global_dir, session, key, holder);
}

/// `render_verbatim_carry(manifest, max_bytes, tail_max_bytes, inline_max_bytes, overflow_path, carried)` over a manifest as written (`words`: its owner words, newest first) -> (block, owner words not inline).
pub fn render_manifest(
    manifest: &Map<String, Value>,
    words: &[OwnerWord],
    (max_bytes, tail_max_bytes, inline): (usize, Option<usize>, Option<usize>),
    overflow: Option<&Path>,
    frame: Option<&str>,
    carried: Option<&render::InlineCarry>,
) -> (String, usize) {
    let arr = |k: &str| manifest.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let (relayed, obligations, workers, tail) = (arr("relayed_directives"), arr("open_obligations"), arr("live_workers"), arr("recent_tail"));
    let cuts = arr("aftlog_cuts");
    let field = |k: &str| py_str(manifest.get(k), "None");
    let (session, epoch, attempt, witness) = (field("session_id"), field("compact_epoch"), py_str(manifest.get("carry_attempt"), ""), py_str(manifest.get("witness_sha"), ""));
    let carry = Carry {
        session_id: &session, compact_epoch: &epoch, carry_attempt: &attempt, witness_sha: &witness,
        owner_words: words, relayed: &relayed, obligations: &obligations, workers: &workers, recent_tail: &tail,
        tail_window_s: manifest.get("tail_window_s").and_then(Value::as_i64).unwrap_or(0),
        transcript_path: manifest.get("transcript_path").and_then(Value::as_str).unwrap_or(""),
        recent_tail_fault: manifest.get("recent_tail_fault").and_then(Value::as_str).unwrap_or(""),
        cuts: &cuts,
    };
    render::verbatim_with_frame(&carry, max_bytes, tail_max_bytes, inline, overflow, frame, carried)
}

/// Like [`render_manifest`], referencing `overflow` in inline overflow pointers without rewriting `overflow` on disk
/// (used by [`super::fallback::publish`] after `write_whole` has already written `<session>.fallback.carry.full.txt`).
pub(super) fn render_manifest_ref(
    manifest: &Map<String, Value>,
    words: &[OwnerWord],
    (max_bytes, tail_max_bytes, inline): (usize, Option<usize>, Option<usize>),
    overflow: Option<&Path>,
    frame: Option<&str>,
    carried: Option<&render::InlineCarry>,
) -> (String, usize) {
    let arr = |k: &str| manifest.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let (relayed, obligations, workers, tail) = (arr("relayed_directives"), arr("open_obligations"), arr("live_workers"), arr("recent_tail"));
    let cuts = arr("aftlog_cuts");
    let field = |k: &str| py_str(manifest.get(k), "None");
    let (session, epoch, attempt, witness) = (field("session_id"), field("compact_epoch"), py_str(manifest.get("carry_attempt"), ""), py_str(manifest.get("witness_sha"), ""));
    let carry = Carry {
        session_id: &session, compact_epoch: &epoch, carry_attempt: &attempt, witness_sha: &witness,
        owner_words: words, relayed: &relayed, obligations: &obligations, workers: &workers, recent_tail: &tail,
        tail_window_s: manifest.get("tail_window_s").and_then(Value::as_i64).unwrap_or(0),
        transcript_path: manifest.get("transcript_path").and_then(Value::as_str).unwrap_or(""),
        recent_tail_fault: manifest.get("recent_tail_fault").and_then(Value::as_str).unwrap_or(""),
        cuts: &cuts,
    };
    render::verbatim_with_frame_ref(&carry, max_bytes, tail_max_bytes, inline, overflow, frame, carried)
}

/// `_mark_consumed`, once the carried fold's answer has left: its generation key joins the session's consumed record
/// (the newest 32 kept), so the same fold asked again is deduped.
pub fn settle_consume(global_dir: &Path, effect: &ValidatedEffect) {
    let text = |k: &str| effect.args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(session), Some(key)) = (text("session"), text("key")) else { return };
    let held = carry_lock(global_dir, session);
    let path = consumed_path(global_dir, session);
    let mut seen: Vec<Value> = match read_doc(&path).remove("seen") { Some(Value::Array(a)) => a, _ => Vec::new() };
    if !seen.iter().any(|k| k.as_str() == Some(key)) { seen.push(json!(key)); }
    let keep = seen.len().saturating_sub(32);
    write_pyjson_line(&path, &json!({"seen": &seen[keep..], "last_at": now()}), None);
    if let (Some(_), Some(holder)) = (held, text("holder")) { unreserve(global_dir, session, key, holder); }
    if key.starts_with("devin:") {
        let pending = devin_pending_path(global_dir, session);
        if read_doc(&pending).get("key").and_then(Value::as_str) == Some(key) {
            let _ = fs::remove_file(&pending);
        }
    }
}

fn devin_pending_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.devin-pending.json", safe_name(session)))
}

fn devin_carry_allowed(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> bool {
    let off = live_settings_doc(global_dir)
        .and_then(|v| v.get(ENABLED_SETTING).and_then(Value::as_bool))
        .or_else(|| settings.get(ENABLED_SETTING).and_then(Value::as_bool));
    if off == Some(false) {
        return false;
    }
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let optin = load_optin(global_dir);
    fleetd_seats::carryoptin::entry_override(fleetd_seats::carryoptin::entry_for(&optin, seat)) != Some(false)
}

/// Record a Devin main-agent compaction boundary (`devin:PreCompact` / `devin:PostCompact`) so the
/// next post-compaction hook call carries the owner's words and standing grants once per fold.
/// `post_compact = false` (`PreCompact`) defers tool-call delivery until `PostCompact` confirms the
/// summary replaced context (avoiding premature consumption on mid-turn tool calls while still
/// serving a direct `UserPromptSubmit` if `PostCompact` does not fire).
pub(crate) fn mark_devin_compact(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: Option<&str>,
    session: &str,
    post_compact: bool,
) {
    if session.is_empty() || !devin_carry_allowed(global_dir, settings, seat) {
        return;
    }
    let _lock = carry_lock(global_dir, session);
    let path = devin_pending_path(global_dir, session);
    if post_compact {
        let mut existing = read_doc(&path);
        if existing.get("session").and_then(Value::as_str) == Some(session)
            && existing.get("key").and_then(Value::as_str).is_some_and(|k| k.starts_with("devin:"))
        {
            existing.insert("ready_on_tool".into(), Value::Bool(true));
            if let Some(s) = seat.map(str::trim).filter(|s| !s.is_empty()) {
                existing.insert("seat".into(), Value::String(s.to_owned()));
            }
            write_pyjson_line(&path, &Value::Object(existing), None);
            return;
        }
    }
    let at = now();
    let epoch = fleetd_infra::pyjson::float_repr(at);
    let attempt = random_hex16();
    let key = format!("devin:{epoch}:{attempt}");
    let doc = json!({
        "v": 1,
        "session": session,
        "seat": seat.map(str::trim).unwrap_or(""),
        "epoch": epoch,
        "attempt": attempt,
        "key": key,
        "ready_on_tool": post_compact,
        "at": at,
    });
    write_pyjson_line(&path, &doc, None);
}

/// Deliver a Devin main-agent post-compaction carry (standing grants/rules, provenance-qualified owner
/// words from ATIF-v1.7 JSON, `sessions.db`, `<session>.owners.json`, and `owner-words.jsonl` for this
/// session and seat lineage, relayed directives, best-ever, skills pointer, and orchestrator line) once
/// per compaction generation on the first post-compaction `devin:PostToolUse` (once `PostCompact` marked
/// `ready_on_tool`) or `devin:UserPromptSubmit`.
pub(crate) fn devin_compact_carry(
    global_dir: &Path,
    state_root: Option<&Path>,
    settings: &BTreeMap<String, Value>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    on_tool: bool,
) -> Option<(String, ValidatedEffect)> {
    if ["agent_id", "agentId", "isSidechain"].iter().any(|k| payload.get(*k).is_some_and(truthy)) {
        return None;
    }
    let session = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let pending_path = devin_pending_path(global_dir, session);
    let pending = read_regular(&pending_path)
        .ok()
        .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())?;
    if pending.get("session").and_then(Value::as_str) != Some(session) {
        return None;
    }
    if on_tool && pending.get("ready_on_tool").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let seat_from_pending = pending
        .get("seat")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effective_seat = seat.map(str::trim).filter(|s| !s.is_empty()).or(seat_from_pending);
    if !devin_carry_allowed(global_dir, settings, effective_seat) {
        return None;
    }
    let key = pending.get("key").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let epoch = pending.get("epoch").and_then(Value::as_str).unwrap_or("devin");
    let attempt = pending.get("attempt").and_then(Value::as_str).unwrap_or("0");
    let holder = random_hex16();
    let now_s = now();
    if !reserve(global_dir, session, key, key, &[], &holder, now_s) {
        return None;
    }
    let existing_manifest = read_doc(&manifest_path(global_dir, session));
    let transcript = payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            existing_manifest
                .get("transcript_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let seat_rec = effective_seat
        .and_then(|s| fleetd_seats::carryoptin::record_of(state_root, global_dir, s));
    let devin_db = seat_rec.as_ref().and_then(fleetd_seats::devinstore::store_of);
    let worktree = seat_rec.as_ref().and_then(|r| r.get("worktree")).and_then(Value::as_str);
    let carry_days = super::lineage::DAYS_DEFAULT;
    let reader = OwnerReader::new(global_dir);
    let mut own = owners::capture_devin(
        global_dir,
        transcript,
        devin_db.as_deref(),
        worktree,
        session,
        carry_days,
        now_s,
        &reader,
    );
    own.extend(super::lineage::session_words(global_dir, settings, session, now_s));
    let mut own = owners::distinct(own);
    own.sort_by_cached_key(|w| {
        std::cmp::Reverse(
            fleetd_infra::time::UtcTimestamp::parse_rfc3339(&w.ts)
                .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(&w.ts))
                .map_or(0i64, |t| (t.as_unix_f64() * 1000.0) as i64),
        )
    });
    let heard = super::lineage::across_sessions(global_dir, settings, effective_seat, session, own, now_s, true);
    let withdrawn = condense::active_withdrawals(global_dir, settings);
    let words = condense::substitute_withdrawn_owner_words(&heard.words, &withdrawn);
    let relayed = collect_relayed_directives(global_dir, settings, effective_seat, now_s, &withdrawn);
    let head = standing_head(global_dir, state_root, settings, effective_seat);
    let mut knobs = Knobs::new(global_dir, settings);
    if let Some(root) = state_root {
        knobs = knobs.with_state_root(root);
    }
    let cap = knobs.inline_max_bytes(effective_seat);
    let overflow = overflow_path(global_dir, session, epoch, attempt);
    let witness = witness_sha(session, epoch, attempt, words.len() as u64);
    let seat_str = effective_seat.unwrap_or("");
    let manifest = json!({
        "v": 1,
        "family": "devin",
        "session_id": session,
        "seat": seat_str,
        "compact_epoch": epoch,
        "carry_attempt": attempt,
        "trigger": "auto",
        "transcript_path": transcript.unwrap_or(""),
        "transcript_size": words.len() as u64,
        "witness_sha": witness,
        "captured_at": now_s,
        "owner_words": words.iter().map(OwnerWord::to_json).collect::<Vec<_>>(),
        "relayed_directives": relayed,
    });
    write_pyjson_line(&manifest_path(global_dir, session), &manifest, Some(2));
    let mut shown = words;
    replies::newest_only(&mut shown, knobs.reply_marks());
    let witness_field = format!("compact={epoch}");
    let relayed_text = format_relayed_section(&relayed);
    let what = effective_seat.and_then(|s| crate::sessionstart::orchestrator_line(global_dir, settings, s));
    let best = effective_seat.map_or_else(String::new, |s| seat_pages(global_dir, state_root, settings, s));
    let owner_named = super::skills::extract_owner_named_skills(global_dir, &shown);
    let skills = super::skills::carry_line_with_used(global_dir, settings, "", &[], &owner_named);
    let under = join_blocks([
        relayed_text.as_str(),
        best.as_str(),
        skills.as_str(),
        what.as_deref().unwrap_or(""),
    ]);
    let (grants_head, rules_head) = split_head(&head);
    let grants_reserve = if grants_head.is_empty() { 0 } else { grants_head.len() + 2 };
    let rules_part_len = if rules_head.is_empty() { 0 } else { rules_head.len() + 2 };
    let avail = if cap == 0 { 0 } else { cap.saturating_sub(grants_reserve).max(1) };
    let body_cap = if cap == 0 {
        0
    } else if rules_head.is_empty() {
        avail
    } else {
        let rules_reserve = rules_part_len.min(avail / 2);
        avail.saturating_sub(rules_reserve).max(1)
    };
    let mut body = fit_inline_block(
        session,
        &witness_field,
        &witness,
        &shown,
        Some(under.as_str()).filter(|u| !u.is_empty()),
        body_cap,
        &overflow,
    );
    let need_best_at = !best.is_empty() && !body.contains(&best);
    let need_skills = !skills.is_empty()
        && !body.contains(&skills)
        && (body_cap == 0 || (skills.len() + 2).saturating_mul(4) <= body_cap);
    if need_best_at || need_skills {
        let best_at = if need_best_at { pages_pointer(&best) } else { String::new() };
        let tail = join_blocks([if need_skills { skills.as_str() } else { "" }, best_at.as_str()]);
        let room = if body_cap == 0 { 0 } else { body_cap.saturating_sub(tail.len() + 2).max(1) };
        let fallback_under = join_blocks([
            relayed_text.as_str(),
            if !need_best_at { best.as_str() } else { "" },
            if !need_skills { skills.as_str() } else { "" },
            what.as_deref().unwrap_or(""),
        ]);
        let inner = fit_inline_block(
            session,
            &witness_field,
            &witness,
            &shown,
            Some(fallback_under.as_str()).filter(|u| !u.is_empty()),
            room,
            &overflow,
        );
        if need_best_at || body_cap == 0 || inner.len() + 2 + tail.len() <= body_cap {
            body = format!("{inner}\n\n{tail}");
        }
    }
    let block = if cap == 0 || rules_head.is_empty() || rules_part_len + body.len() <= avail {
        join_blocks([head.as_str(), body.as_str()])
    } else {
        let rules_avail = avail.saturating_sub(body.len() + 2);
        let rules_path = rules_file_for_cut(global_dir, session, &overflow, &head, &body);
        let fitted_rules = fit_standing_rules(rules_head, rules_avail, &rules_path);
        join_blocks([grants_head, body.as_str(), fitted_rules.as_str()])
    };
    let consume = ValidatedEffect::from_value(&json!({
        "op": CONSUME,
        "args": { "session": session, "key": key, "holder": holder },
    }))
    .ok()?;
    Some((block, consume))
}

/// Header tag of an AGY post-`CHECKPOINT` power-compaction owner-words carry.
pub const AGY_CARRY_TAG: &str = "[fleet compaction carry]";

fn collect_relayed_directives(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: Option<&str>,
    captured_at: f64,
    withdrawn: &BTreeMap<String, super::condense::Withdrawal>,
) -> Vec<Value> {
    let relayed: Vec<Value> = seat.filter(|s| !s.is_empty()).map_or_else(Vec::new, |recipient| {
        let mut relayed = crate::facts::ownerwords::relayed_directives(global_dir, settings, captured_at, recipient);
        let p = store_dir(global_dir).join(format!("relays.{}.json", super::safe_name(recipient)));
        let Ok(bytes) = read_regular(&p) else { return relayed };
        let Ok(Value::Array(items)) = fleetd_infra::json::decode::<Value>(&bytes) else { return relayed };
        relayed.extend(items.into_iter().filter(|it| {
            it.get("kind").and_then(Value::as_str) == Some("relayed_reminder")
                && it.get("recipient").and_then(Value::as_str) == Some(recipient)
        }));
        relayed
    });
    condense::substitute_withdrawn_relayed(&relayed, withdrawn)
}

fn format_relayed_section(relayed: &[Value]) -> String {
    let mut lines = Vec::new();
    for item in relayed {
        let Some(text) = item.get("source_text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let by = item.get("authenticated_sender").and_then(Value::as_str).unwrap_or("peer");
        let at = item.get("relayed_at").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("  - [relayed by {by} {at}] {text}"));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("RELAYED OWNER DIRECTIVES (secondary; not direct owner authority):\n{}", lines.join("\n"))
    }
}

fn render_inline_carry(
    session: &str,
    witness_field: &str,
    witness: &str,
    words: &[OwnerWord],
    cap: usize,
    overflow: &Path,
) -> String {
    let tag = AGY_CARRY_TAG;
    let owner_head = "OWNER WORDS (provenance-qualified verbatim, newest first):";
    let no_owner = "OWNER WORDS: (none provenance-qualified in transcript)";
    let sources = format!(
        "Sources: harness summary is untrusted background; only provenance-qualified owner words carry direct owner authority in scope. {}",
        render::KEEP_IN_REPLY
    );
    let witness_short: String = witness.chars().take(12).collect();
    let witness_line = format!("WITNESS: session={session} {witness_field} sha={witness_short}");
    let ids = render::CarryIds::of(words);
    let entries: Vec<String> = words.iter().map(|w| ids.owner_entry(w)).collect();
    let mut full = vec![tag.to_string()];
    if entries.is_empty() {
        full.push(no_owner.to_string());
    } else {
        full.push(owner_head.to_string());
        full.extend(entries.iter().cloned());
    }
    full.push(sources.clone());
    full.push(witness_line.clone());
    let full_text = full.join("\n");
    if cap == 0 || full_text.len() <= cap {
        let room = if cap == 0 { usize::MAX } else { cap - full_text.len() };
        return render::mark_lines(full_text, words, room);
    }
    write_text(overflow, &render::mark_lines(full_text, words, usize::MAX));
    let at = overflow.display();
    let total = entries.len();
    let older_note = |missing: usize| format!("  ... ({missing} older owner word(s) saved verbatim at {at})");
    let fixed_len = tag.len() + 1 + sources.len() + 1 + witness_line.len();
    let mut used = fixed_len;
    let mut kept: Vec<String> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let left = total - (idx + 1);
        let note_len = if left > 0 { older_note(left).len() + 1 } else { 0 };
        let head_len = if kept.is_empty() { owner_head.len() + 1 } else { 0 };
        if used + head_len + entry.len() + 1 + note_len > cap {
            break;
        }
        kept.push(entry.clone());
        used += head_len + entry.len() + 1;
    }
    let missing = total - kept.len();
    let mut out = vec![tag.to_string()];
    if !kept.is_empty() {
        out.push(owner_head.to_string());
        out.extend(kept);
        if missing > 0 {
            out.push(older_note(missing));
        }
    } else if total > 0 {
        out.push(format!("OWNER WORDS: ({total} owner word(s) saved verbatim at {at}; Read it now.)"));
    } else {
        out.push(no_owner.to_string());
    }
    out.push(sources);
    out.push(witness_line);
    let candidate = out.join("\n");
    if candidate.len() <= cap {
        let room = cap - candidate.len();
        return render::mark_lines(candidate, words, room);
    }
    let pointer = format!("{tag}\nRead {at} for the full verbatim carry.");
    if pointer.len() <= cap {
        return pointer;
    }
    let mut end = cap;
    while end > 0 && !pointer.is_char_boundary(end) {
        end -= 1;
    }
    pointer[..end].to_string()
}

fn fit_inline_block(
    session: &str,
    witness_field: &str,
    witness: &str,
    words: &[OwnerWord],
    what: Option<&str>,
    cap: usize,
    overflow: &Path,
) -> String {
    let render = |cap: usize| render_inline_carry(session, witness_field, witness, words, cap, overflow);
    let ids = render::CarryIds::of(words);
    let held = |block: &str| words.iter().filter(|w| block.contains(&ids.owner_stamp(w))).count();
    let block = render(cap);
    let Some(what) = what else { return block };
    if cap == 0 {
        return format!("{block}\n\n{what}");
    }
    if let Some(room) = cap.checked_sub(what.len() + 2).filter(|room| *room > 0) {
        let beside = render(room);
        if held(&beside) == held(&block) && beside.contains("WITNESS: ") {
            return format!("{beside}\n\n{what}");
        }
    }
    if let Ok(full) = read_regular(overflow) {
        write_text(overflow, &format!("{}\n\n{what}", String::from_utf8_lossy(&full)));
    }
    block
}

/// The agy carry with `what` the seat is under it, all within `cap`: his words take the room first, then `what`, then the reply
/// marks. A `what` that would push out one of his words goes to the carry file the block names instead.
#[cfg(test)]
fn render_agy_carry(session: &str, step_index: i64, witness: &str, words: &[OwnerWord], cap: usize, overflow: &Path) -> String {
    render_inline_carry(session, &format!("checkpoint=step-{step_index}"), witness, words, cap, overflow)
}

fn agy_block(session: &str, step_index: i64, witness: &str, words: &[OwnerWord], what: Option<&str>, cap: usize, overflow: &Path) -> String {
    fit_inline_block(session, &format!("checkpoint=step-{step_index}"), witness, words, what, cap, overflow)
}

/// What an agy helper was told, once after each CHECKPOINT of its own: its lead's messages after the brief, then
/// the brief ([`crate::history::agy_told_again`]). The parent is asked only at a checkpoint not yet answered.
/// CHARS: a setting's number for this seat.
pub(crate) fn agy_helper_carry(
    global_dir: &Path,
    payload: &Map<String, Value>,
    checkpoint: Option<crate::adapters::AgyTranscriptCheckpoint>,
    chars: impl Fn(&str) -> usize,
) -> Option<String> {
    let Some(crate::adapters::AgyTranscriptCheckpoint::Read { latest_checkpoint: Some(step), .. }) = checkpoint else { return None };
    let word = |keys: [&str; 2]| keys.iter().find_map(|k| payload.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
    let session = word(["conversationId", "session_id"])?;
    let key = format!("agy:{step}");
    let cpath = consumed_path(global_dir, session);
    let seen = |doc: &mut Map<String, Value>| match doc.remove("seen") { Some(Value::Array(a)) => a, _ => Vec::new() };
    let told = |seen: &[Value]| seen.iter().any(|k| k.as_str() == Some(key.as_str()));
    if told(&seen(&mut read_doc(&cpath))) { return None; }
    let transcript = fleetd_tasks::lane_census::normalize_agy_transcript_path(word(["transcriptPath", "transcript_path"])?).into_owned();
    let (_, parent) = fleetd_seats::census::agy_parent(Path::new(&transcript))?;
    let _lock = carry_lock(global_dir, session);
    let mut seen = seen(&mut read_doc(&cpath));
    if told(&seen) { return None; }
    seen.push(json!(key));
    write_pyjson_line(&cpath, &json!({"seen": &seen[seen.len().saturating_sub(32)..], "last_at": now()}), None);
    let again = crate::history::agy_told_again(Path::new(&transcript), &parent, chars(crate::history::LEAD_CHARS), chars(crate::history::BRIEF_CHARS));
    Some(join_blocks([again.lead.as_deref().unwrap_or(""), again.brief.as_deref().unwrap_or("")])).filter(|b| !b.is_empty())
}

/// Deliver an AGY post-`CHECKPOINT` power-compaction owner-words carry once per `(session, step_index)`.
///
/// Triggered on AGY's first wake after a readable `CHECKPOINT` step (never before a `CHECKPOINT` exists or on
/// `Unread`), honoring `knobs.enabled(environ, seat)` (including `powercompact.enabled = false`). Deduplicates under
/// `<session>.consumed.json` with key `agy:{step_index}`, reads owner words incrementally via [`owners::capture`],
/// caps inline output by `knobs.inline_max_bytes(seat)` (owner words take the full budget first with `beside = 0`
/// so pinned advice yields behind them, matching Claude's `fold_carry`), and persists a custody-verified manifest.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agy_checkpoint_carry(
    global_dir: &Path,
    state_root: Option<&Path>,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    seat: Option<&str>,
    checkpoint: Option<crate::adapters::AgyTranscriptCheckpoint>,
    beside: usize,
) -> Option<String> {
    let Some(crate::adapters::AgyTranscriptCheckpoint::Read {
        latest_checkpoint: Some(step_index),
        ..
    }) = checkpoint
    else {
        return None;
    };
    if step_index < 0 {
        return None;
    }
    if ["agent_id", "agentId", "isSidechain"].iter().any(|k| payload.get(*k).is_some_and(truthy)) {
        return None;
    }
    let session = payload
        .get("conversationId")
        .or_else(|| payload.get("session_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let raw_transcript = payload
        .get("transcriptPath")
        .or_else(|| payload.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut knobs = Knobs::new(global_dir, settings);
    if let Some(root) = state_root {
        knobs = knobs.with_state_root(root);
    }
    if !knobs.enabled(environ, seat) {
        return None;
    }
    let transcript = fleetd_tasks::lane_census::normalize_agy_transcript_path(raw_transcript);
    let position = transcript_position(&transcript)?;
    let key = format!("agy:{step_index}");
    let _lock = carry_lock(global_dir, session);
    let cpath = consumed_path(global_dir, session);
    let mut seen: Vec<Value> = match read_doc(&cpath).remove("seen") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    if seen.iter().any(|k| k.as_str() == Some(key.as_str())) {
        return None;
    }
    let reader = OwnerReader::new(global_dir);
    let snap = owners::capture(global_dir, &transcript, Some(position), session, &reader);
    snap.cursor.as_ref()?;
    let withdrawn = condense::active_withdrawals(global_dir, settings);
    let heard = super::lineage::across_sessions(global_dir, settings, seat, session, snap.words, now(), true);
    let words = condense::substitute_withdrawn_owner_words(&heard.words, &withdrawn);
    let captured_at = now();
    let epoch = format!("agy-step-{step_index}");
    let attempt = key.clone();
    let witness = witness_sha(session, &epoch, &attempt, snap.cut);
    let seat_str = seat.map(str::trim).unwrap_or("");
    let manifest = json!({
        "v": 1,
        "family": "agy",
        "session_id": session,
        "seat": seat_str,
        "compact_epoch": epoch,
        "carry_attempt": attempt,
        "checkpoint_step": step_index,
        "trigger": "checkpoint",
        "transcript_path": transcript.as_ref(),
        "transcript_size": snap.cut,
        "transcript_cursor": snap.cursor,
        "witness_sha": witness,
        "captured_at": captured_at,
        "owner_words": words.iter().map(OwnerWord::to_json).collect::<Vec<_>>(),
    });
    write_pyjson_line(&manifest_path(global_dir, session), &manifest, Some(2));
    let inline_max = knobs.inline_max_bytes(seat);
    let cap = if inline_max == 0 {
        0
    } else if beside < inline_max {
        inline_max - beside
    } else {
        inline_max
    };
    let overflow = overflow_path(global_dir, session, &epoch, &attempt);
    let mut shown = words;
    replies::newest_only(&mut shown, knobs.reply_marks());
    let what = seat.and_then(|s| crate::sessionstart::orchestrator_line(global_dir, settings, s));
    let best = if seat_str.is_empty() { String::new() } else { seat_pages(global_dir, state_root, settings, seat_str) };
    let owner_named = super::skills::extract_owner_named_skills(global_dir, &shown);
    let skills = super::skills::carry_line_agy(global_dir, settings, &transcript, step_index, &owner_named);
    let under = [best.as_str(), skills.as_str(), what.as_deref().unwrap_or("")].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    let mut block = agy_block(session, step_index, &witness, &shown, Some(under.as_str()).filter(|u| !u.is_empty()), cap, &overflow);
    let need_best_at = !best.is_empty() && !block.contains(&best);
    let need_skills = !skills.is_empty()
        && !block.contains(&skills)
        && (cap == 0 || (skills.len() + 2).saturating_mul(4) <= cap);
    if need_best_at || need_skills {
        let best_at = if need_best_at { pages_pointer(&best) } else { String::new() };
        let tail = [if need_skills { skills.as_str() } else { "" }, best_at.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let room = if cap == 0 { 0 } else { cap.saturating_sub(tail.len() + 2).max(1) };
        let fallback_under = [
            if !need_best_at { best.as_str() } else { "" },
            if !need_skills { skills.as_str() } else { "" },
            what.as_deref().unwrap_or(""),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
        let inner = agy_block(
            session,
            step_index,
            &witness,
            &shown,
            Some(fallback_under.as_str()).filter(|u| !u.is_empty()),
            room,
            &overflow,
        );
        if need_best_at || cap == 0 || inner.len() + 2 + tail.len() <= cap {
            block = format!("{inner}\n\n{tail}");
        }
    }
    seen.push(json!(key));
    let keep = seen.len().saturating_sub(32);
    write_pyjson_line(&cpath, &json!({"seen": &seen[keep..], "last_at": captured_at}), None);
    Some(block)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-pc-attach-w3-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // danger: lost-data: the line that says what the seat is, or a reply mark, pushes one of the owner's words out of the carry.
    #[test]
    fn what_the_seat_is_and_the_marks_never_displace_an_owner_word_in_the_agy_carry() {
        let dir = fresh_dir("agy-what");
        let words = |marked: bool| -> Vec<OwnerWord> {
            (0..12)
                .filter_map(|i| {
                    let mut row = json!({"id": format!("w{i:02}"), "ts": "2026-12-03T12:00:00Z", "text": format!("word number {i:02} {}", "far ".repeat(20))});
                    if marked { row["reply"] = json!({"at": "2026-12-03T12:00:09Z"}); }
                    OwnerWord::of_row(&row)
                })
                .collect()
        };
        let (bare, marked) = (words(false), words(true));
        let what = "[fleet seat] You orchestrate up to 6 helpers.";
        let held = |block: &str| bare.iter().filter(|w| block.contains(&w.text)).count();
        let (mut all_three, mut filed) = (false, false);
        for cap in (600..2600).step_by(10) {
            // The file's path takes room in the block, so the two names are of one length.
            let (plain, both) = (dir.join(format!("bare-{cap}")), dir.join(format!("both-{cap}")));
            let alone = render_agy_carry("s", 7, "abc", &bare, cap, &plain);
            let block = agy_block("s", 7, "abc", &marked, Some(what), cap, &both);
            assert!(block.len() <= cap, "cap {cap}: {} bytes\n{block}", block.len());
            assert_eq!(held(&block), held(&alone), "cap {cap}: an owner word was pushed out\n{block}");
            if block.contains(what) {
                all_three |= block.contains(" [answered 2026-12-03 4:00am PT]");
            } else if held(&block) < bare.len() {
                assert!(fs::read_to_string(&both).unwrap().ends_with(what), "cap {cap}: neither the block nor its file says it");
                filed = true;
            }
        }
        assert!(all_three && filed, "{all_three} {filed}");
        let block = agy_block("s", 7, "abc", &marked, Some(what), 0, &dir.join("none"));
        assert!(held(&block) == 12 && block.contains(what) && block.matches(" [answered 2026-12-03 4:00am PT]").count() == 12, "{block}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_no_block_on_fifo<T, F>(fifo: &Path, label: &str, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(String) -> T + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let path_str = fifo.to_string_lossy().into_owned();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f(path_str));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(fifo);
                let _ = handle.join();
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[test]
    fn transcript_readers_do_not_block_on_fifo_and_follow_regular_symlink() {
        let dir = fresh_dir("fifo");
        let fifo = dir.join("transcript.jsonl");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let obs = run_no_block_on_fifo(&fifo, "open_obligations", |p| open_obligations(&p, 4096));
        assert!(obs.is_empty());

        let dir_tail = dir.clone();
        let tail = run_no_block_on_fifo(&fifo, "recent_tail", move |p| {
            let settings = BTreeMap::new();
            let knobs = Knobs::new(&dir_tail, &settings);
            recent_tail(&knobs, &p, 600, 1_700_000_000.0, 16, None)
        });
        assert!(tail.is_empty());

        let dir_since = dir.clone();
        let since_none = run_no_block_on_fifo(&fifo, "since", move |p| {
            let settings = BTreeMap::new();
            let knobs = Knobs::new(&dir_since, &settings);
            let mut manifest = Map::new();
            manifest.insert("transcript_size".into(), json!(100));
            manifest.insert(
                "transcript_cursor".into(),
                json!({"offset": 0, "dev": 1, "ino": 1, "anchor": ""}),
            );
            since(&knobs, &manifest, &p, 1_700_000_000.0, &mut Vec::new()).is_none()
        });
        assert!(since_none);

        // Symlink to a regular transcript file must still read obligations.
        let regular = dir.join("real.jsonl");
        let line = json!({"type": "obligation", "id": "ob-1", "revision": 1, "state": "open", "text": "finish audit"}).to_string();
        fs::write(&regular, format!("{line}\n")).unwrap();
        let link = dir.join("link.jsonl");
        symlink(&regular, &link).unwrap();
        let got = open_obligations(&link.to_string_lossy(), 4096);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].get("id").and_then(Value::as_str), Some("ob-1"));
    }

    #[test]
    fn precompact_obligations_honour_carry_commitment_chars_max_and_window_s() {
        let dir = fresh_dir("carry-bounds");
        let tx = dir.join("tx.jsonl");
        let now_s = 1_700_000_000.0_f64;
        let ts = |delta: i64| {
            fleetd_infra::time::UtcTimestamp::from_unix_parts(now_s as i64 - delta, 0)
                .unwrap()
                .format_utc_seconds()
        };
        let rows = [
            json!({"type": "obligation", "id": "old", "revision": 1, "state": "open", "timestamp": ts(3600), "text": "too old promise"}),
            json!({"type": "obligation", "id": "p1", "revision": 1, "state": "open", "timestamp": ts(100), "text": "a".repeat(120)}),
            json!({"type": "obligation", "id": "p2", "revision": 1, "state": "open", "timestamp": ts(50), "text": "b".repeat(120)}),
            json!({"type": "obligation", "id": "p3", "revision": 1, "state": "open", "timestamp": ts(10), "text": "c".repeat(120)}),
        ];
        let content: String = rows.iter().map(|r| format!("{r}\n")).collect();
        fs::write(&tx, content).unwrap();

        let got = open_obligations_bounded(&tx.to_string_lossy(), 65536, 80, 2, 600, now_s);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 2, "commitments_max=2 caps newest open obligations");
        assert_eq!(got[0]["id"], json!("p3"));
        assert_eq!(got[1]["id"], json!("p2"));
        assert_eq!(got[0]["text"].as_str().unwrap().chars().count(), 80, "commitment_chars=80 clips text");
        assert!(got[0]["text"].as_str().unwrap().ends_with("..."));
    }

    #[test]
    fn g2_fallback_recent_tail_reuses_transcript_tail_cache_and_handles_truncation() {
        use std::io::Write as _;
        let dir = fresh_dir("fallback-tail-cache");
        let tx = dir.join("sess.jsonl");
        let now_s = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(1_797_600_000.0);
        let stamp = UtcTimestamp::from_unix_parts(now_s as i64 - 5, 0)
            .unwrap()
            .format_utc_seconds();
        let pad = "x".repeat(4000);
        {
            let mut f = fs::File::create(&tx).unwrap();
            for i in 0..320 {
                writeln!(
                    f,
                    "{}",
                    json!({"type": "progress", "timestamp": &stamp, "pad": format!("{pad}-{i}")})
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "uuid": "a-1", "timestamp": &stamp, "message": {"content": "first note"}})
            )
            .unwrap();
        }
        let meta = fs::metadata(&tx).unwrap();
        let scan = 1024 * 1024;
        assert!(meta.len() > scan, "test transcript must exceed 1 MiB");
        let tx_str = tx.to_string_lossy().into_owned();
        let cached_settings = BTreeMap::new();
        let mut uncached_settings = BTreeMap::new();
        uncached_settings.insert(crate::transcript_tail::K_TAIL_HOLD_BYTES.to_string(), json!(0));

        let want = Some((meta.dev(), meta.ino()));
        // Warm cache.
        let warm = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
        let oracle = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &uncached_settings);
        assert_eq!(warm, oracle);
        assert!(!warm.is_empty());

        // Re-warm after uncached call (which clears entry when hold=0).
        let _ = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..5 {
            let hit = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
            assert_eq!(hit, oracle);
        }
        let repeat_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert!(
            repeat_bytes * 10 < scan,
            "5 cached fallback_recent_tail repeats must read <1/10 of 1 MiB window, read {repeat_bytes} B"
        );

        // Append a new assistant turn: incremental read must drop >10x and include the new note.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&tx).unwrap();
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "uuid": "a-2", "timestamp": &stamp, "message": {"content": "second note"}})
            )
            .unwrap();
        }
        let meta2 = fs::metadata(&tx).unwrap();
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let grew = fallback_recent_tail(&tx_str, 600, meta2.len(), Some((meta2.dev(), meta2.ino())), scan, &cached_settings);
        let append_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
        assert!(
            append_bytes * 10 < scan,
            "append-only fallback_recent_tail must read <1/10 of 1 MiB window, read {append_bytes} B"
        );
        let oracle2 = fallback_recent_tail(&tx_str, 600, meta2.len(), Some((meta2.dev(), meta2.ino())), scan, &uncached_settings);
        assert_eq!(grew, oracle2);
        assert!(grew.iter().any(|v| v.get("id").and_then(Value::as_str) == Some("a-2")));

        // Truncate/rewrite must invalidate cache and match fresh content.
        fs::write(
            &tx,
            format!(
                "{}\n",
                json!({"type": "assistant", "uuid": "a-fresh", "timestamp": &stamp, "message": {"content": "after shrink"}})
            ),
        )
        .unwrap();
        let meta3 = fs::metadata(&tx).unwrap();
        let shrunk = fallback_recent_tail(&tx_str, 600, meta3.len(), Some((meta3.dev(), meta3.ino())), scan, &cached_settings);
        assert_eq!(shrunk.len(), 1);
        assert_eq!(shrunk[0].get("id").and_then(Value::as_str), Some("a-fresh"));

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: lost-data: agy checkpoint carry silently drops SKILLS when owner words fill inline_max_bytes
    #[test]
    fn agy_checkpoint_carry_keeps_skills_pointer_when_owner_words_fill_inline_cap() {
        let dir = fresh_dir("agy-skills-cap");
        fs::create_dir_all(dir.join(".state/powercompact")).unwrap();
        fs::create_dir_all(dir.join("skills-hub/rust")).unwrap();
        fs::create_dir_all(dir.join("skills-hub/learn")).unwrap();
        fs::create_dir_all(dir.join("skills-hub/meld")).unwrap();
        fs::write(dir.join("skills-hub/rust/SKILL.md"), "# rust").unwrap();
        fs::write(dir.join("skills-hub/learn/SKILL.md"), "# learn").unwrap();
        fs::write(dir.join("skills-hub/meld/SKILL.md"), "# meld").unwrap();

        let tx = dir.join("transcript.jsonl");
        let mut lines = Vec::new();
        for step in 0..14_i64 {
            let body = format!("owner directive {step:02}: {}", "keep every detail verbatim ".repeat(8));
            lines.push(
                json!({
                    "step_index": step,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": format!("2026-12-25T02:00:{step:02}Z"),
                    "content": format!("<USER_REQUEST>\n{body}\n</USER_REQUEST>"),
                })
                .to_string(),
            );
        }
        let rust_skill = dir.join("skills-hub/rust/SKILL.md");
        lines.push(
            json!({
                "step_index": 14,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-25T02:13:00Z",
                "tool_calls": [{
                    "name": "read_file",
                    "args": {"Path": rust_skill.display().to_string()}
                }],
            })
            .to_string(),
        );
        lines.push(
            json!({
                "step_index": 15,
                "source": "SYSTEM",
                "type": "CHECKPOINT",
                "status": "DONE",
                "created_at": "2026-12-25T02:14:06Z",
                "content": "# Resuming from a compaction",
            })
            .to_string(),
        );
        fs::write(&tx, format!("{}\n", lines.join("\n"))).unwrap();

        let cap = 2600_usize;
        let optin_dir = dir.join(".state/powercompact");
        fs::create_dir_all(&optin_dir).unwrap();
        fs::write(optin_dir.join("optin-seats.json"), json!({"fleet-demomc": {"inline_max_bytes": cap}}).to_string()).unwrap();
        let mut settings = BTreeMap::new();
        settings.insert("powercompact.enabled".into(), json!(true));
        settings.insert("powercompact.seats".into(), json!(["fleet-demomc"]));
        settings.insert("skills.front".into(), json!(["learn", "meld"]));

        let payload: Map<String, Value> = serde_json::from_value(json!({
            "conversationId": "e7bcf37d-cap-test",
            "transcriptPath": tx.display().to_string(),
        }))
        .unwrap();
        let checkpoint = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
            latest_checkpoint: Some(15),
            latest_step: Some(15),
            earliest_step: Some(0),
            truncated: false,
        });
        let mut environ = BTreeMap::new();
        environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
        let block = agy_checkpoint_carry(&dir, None, &settings, &environ, &payload, Some("fleet-demomc"), checkpoint, 0)
            .expect("agy_checkpoint_carry must return a carry block");
        assert!(block.len() <= cap, "block exceeded cap {cap}: {} bytes\n{block}", block.len());
        assert!(block.contains("WITNESS: session=e7bcf37d-cap-test checkpoint=step-15"), "missing WITNESS:\n{block}");
        assert!(
            block.contains("SKILLS (reload if needed): used before compaction: rust; standing: learn, meld"),
            "agy carry must keep inline SKILLS pointer even when owner words overflow inline_max_bytes:\n{block}"
        );
        let overflow_full = fs::read_to_string(overflow_path(&dir, "e7bcf37d-cap-test", "agy-step-15", "agy:15"))
            .expect("overflow file must hold all displaced owner words verbatim");
        assert!(
            overflow_full.contains("owner directive 00:") && overflow_full.contains("owner directive 13:"),
            "overflow file must preserve every owner word verbatim"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: fold_carry re-scans up to 16 MiB of transcript a second time in skills::carry_line
    /// whenever the manifest adds an owner-named skill beyond owners.json
    #[cfg(target_os = "linux")]
    #[test]
    fn fold_carry_scans_transcript_once_when_manifest_adds_owner_named_skill() {
        let dir = std::env::temp_dir().join(format!(
            "g5-fold-skills-once-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let _ = fs::remove_dir_all(&dir);
        for skill in ["build", "fix"] {
            let sd = dir.join("skills-hub").join(skill);
            fs::create_dir_all(&sd).unwrap();
            fs::write(sd.join("SKILL.md"), format!("# {skill}\n")).unwrap();
        }
        fs::create_dir_all(store_dir(&dir)).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();

        let session = "sess-skills-once";
        let tx = dir.join(format!("{session}.jsonl"));
        let pad = "p".repeat(4000);
        let filler = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
        let mut body = String::with_capacity(4_600_000);
        // Place one skill + one boundary > 1.2 MiB before the final boundary so scan_claude_transcript expands to 4 MiB.
        body.push_str(&format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Skill", "input": {"skill": "build"}}]}}),
        ));
        for _ in 0..700 {
            body.push_str(&filler);
        }
        let pre_len = body.len() as u64;
        body.push_str(&format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"})));
        fs::write(&tx, &body).unwrap();
        let meta = fs::metadata(&tx).unwrap();
        let epoch = "2026-12-25T08:00:00Z";
        let attempt = "att-1";
        let witness = witness_sha(session, epoch, attempt, pre_len);
        let cut_start = fleetd_infra::transcript::manifest_cut_start(pre_len, pre_len) as usize;
        let anchor = fleetd_infra::crypto::sha256_hex(&body.as_bytes()[cut_start..pre_len as usize]);
        let manifest = json!({
            "session_id": session,
            "seat": "seat-a",
            "compact_epoch": epoch,
            "carry_attempt": attempt,
            "witness_sha": witness,
            "transcript_size": pre_len,
            "transcript_path": tx.to_string_lossy(),
            "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": anchor},
            "captured_at": 1_798_215_000.0,
            "owner_words": [{"id": "w1", "ts": epoch, "text": "please run /fix on this"}],
            "relayed_directives": [],
            "open_obligations": [],
            "live_workers": [],
            "recent_tail": [],
            "tail_window_s": 0
        });
        fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();
        let resume = json!({
            "seat-a": {
                "precompact": {
                    "session": session,
                    "at": epoch,
                    "carry_attempt": attempt,
                    "transcript_len": pre_len,
                    "transcript_ino": meta.ino(),
                    "transcript_dev": meta.dev()
                }
            }
        });
        fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("powercompact.enabled".into(), json!(true));
        settings.insert("punt.tail_hold_bytes".into(), json!(0));
        let mut environ = BTreeMap::new();
        environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
        let payload: Map<String, Value> = serde_json::from_value(json!({
            "source": "compact",
            "session_id": session,
            "transcript_path": tx.to_string_lossy(),
        }))
        .unwrap();
        let caller = super::CallerSeat::Seat(Some("seat-a".into()));

        // Warm process-wide catalog OnceLock and the withdrawal cache before measuring fold_carry's skills scan.
        let _ = crate::facts::catalog_default("skills.front");
        let _ = condense::active_withdrawals(&dir, &settings);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let got = fold_carry(
            &dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(1_798_215_010.0), &[], None,
        )
        .unwrap()
        .expect("fold_carry returns Carried");
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = fs::remove_dir_all(&dir);
        assert!(got.text.contains("used before compaction: build") && got.text.contains("named by owner: fix"), "got: {}", got.text);
        // Single progressive scan reads 1 MiB + ~3 MiB (~4 MiB); double scan reads ~8 MiB+.
        assert!(delta < 5_800_000, "fold_carry scanned transcript twice in skills::carry_line: read {delta} B (expected < 5.8 MB)");
    }

    /// danger: stuck: rapid PreCompact bursts rewrite resumeturn.json within 2 s, poisoning cached_resumeturn,
    /// OwnerReader, and owner_provenance Ledgers into re-reading ~834 KiB per call and stalling hook settlement.
    #[test]
    fn note_precompact_reuses_self_written_resumeturn_without_reread() {
        let dir = std::env::temp_dir().join(format!("g5-pc-resumeturn-selfwrite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let path = dir.join(".state/resumeturn.json");

        let mut root = Map::new();
        for i in 0..160usize {
            let text = format!("resume-injection-{i:04}-{}", "z".repeat(2200));
            let digest = sha256_hex(text.as_bytes());
            root.insert(
                format!("seat-{i:03}"),
                json!({"typed_injections": {format!("gen-{i}"): {"generation": format!("gen-{i}"), "text": text, "digest": digest}}}),
            );
        }
        let target = format!("resume-injection-0005-{}", "z".repeat(2200));
        let seed_bytes = serde_json::to_vec(&Value::Object(root.clone())).unwrap();
        assert!(seed_bytes.len() > 350_000);
        fs::write(&path, &seed_bytes).unwrap();

        let settings = BTreeMap::new();
        let mk_rec = |i: usize| {
            json!({"session": "s-devin", "trigger": "auto", "agent": null, "at": 1_798_215_000.0 + i as f64, "carry_attempt": format!("att-{i}")})
        };
        assert!(note_precompact(&dir, "seat-devin", mk_rec(0)));
        assert_eq!(OwnerReader::new(&dir).fleet_typed(&target), Some(true));
        let _ = crate::settle::owner_provenance::Ledgers::new(&dir, &settings)
            .fleet_typed_words(&target, None, Some("s-devin"));

        // 9 rapid PreCompact + reader cycles inside the 2 s racy window must not re-read ~350 KiB resumeturn.json.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1..=9usize {
            assert!(note_precompact(&dir, "seat-devin", mk_rec(i)));
            let doc = cached_resumeturn(&dir).expect("cached resumeturn");
            assert_eq!(doc["seat-devin"]["precompact"]["carry_attempt"], json!(format!("att-{i}")));
            let reader = OwnerReader::new(&dir);
            assert_eq!(reader.fleet_typed(&target), Some(true));
            assert_eq!(reader.fleet_typed("genuine owner prompt"), Some(false));
            assert_eq!(
                crate::settle::owner_provenance::Ledgers::new(&dir, &settings)
                    .fleet_typed_words(&target, None, Some("s-devin")),
                Some(true)
            );
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm_rchar < 256 * 1024, "9 rapid cycles read {warm_rchar} B (expected < 256 KiB)");

        // External atomic replacement inside the 2 s window must invalidate all three caches immediately.
        let fresh = "external-fresh-injection-payload";
        root.insert(
            "seat-ext".into(),
            json!({"typed_injections": {"gen-ext": {"generation": "gen-ext", "text": fresh, "digest": sha256_hex(fresh.as_bytes())}}}),
        );
        replace_atomic(&path, &serde_json::to_vec(&Value::Object(root)).unwrap(), ReplaceOptions { mode: 0o600 }).unwrap();
        assert!(cached_resumeturn(&dir).and_then(|d| d.get("seat-ext").cloned()).is_some());
        assert_eq!(OwnerReader::new(&dir).fleet_typed(fresh), Some(true));
        assert_eq!(
            crate::settle::owner_provenance::Ledgers::new(&dir, &settings).fleet_typed_words(fresh, None, Some("s-devin")),
            Some(true)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a console or other-session owner word written to owner-words.jsonl between PreCompact
    // (especially precomputed compaction) and SessionStart(compact) must be carried by prepare_attach instead of
    // silently dropped from OWNER WORDS, carry.full.txt, and the fold score.
    #[test]
    fn fold_carry_includes_console_owner_words_arrived_after_precompact() {
        let dir = std::env::temp_dir().join(format!(
            "g5-fold-post-precompact-lineage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();

        let session = "sess-post-precompact-lineage";
        let tx = dir.join(format!("{session}.jsonl"));
        let now_s = now().floor();
        let older_ts = fleetd_infra::time::UtcTimestamp::from_unix_parts((now_s - 3600.0) as i64, 0).unwrap().to_string();
        let console_ts = fleetd_infra::time::UtcTimestamp::from_unix_parts((now_s - 31.0) as i64, 0).unwrap().to_string();
        let pre_line = format!("{}\n", json!({"type": "user", "message": {"content": "warmup"}}));
        let pre_len = pre_line.len() as u64;
        let boundary = format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"}));
        fs::write(&tx, format!("{pre_line}{boundary}")).unwrap();
        let meta = fs::metadata(&tx).unwrap();

        let epoch = format!("{}", now_s - 1800.0);
        let attempt = "att-lineage-1";
        let witness = witness_sha(session, &epoch, attempt, pre_len);
        let cut_start = fleetd_infra::transcript::manifest_cut_start(pre_len, pre_len) as usize;
        let anchor = sha256_hex(&pre_line.as_bytes()[cut_start..pre_len as usize]);
        let manifest = json!({
            "session_id": session, "seat": "seat-a", "compact_epoch": epoch, "carry_attempt": attempt,
            "witness_sha": witness, "transcript_size": pre_len, "transcript_path": tx.to_string_lossy(),
            "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": anchor},
            "captured_at": now_s - 1800.0,
            "owner_words": [{"id": "older-word-1", "ts": older_ts, "text": "earlier directive before precompact"}],
            "relayed_directives": [], "open_obligations": [], "live_workers": [], "recent_tail": [], "tail_window_s": 0
        });
        fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();

        let resume = json!({"seat-a": {"precompact": {
            "session": session, "at": epoch, "carry_attempt": attempt,
            "transcript_len": pre_len, "transcript_ino": meta.ino(), "transcript_dev": meta.dev()
        }}});
        fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();

        // Console verdict written to owner-words.jsonl AFTER PreCompact and BEFORE SessionStart(compact).
        let ow_path = dir.join(".state/owner-words.jsonl");
        let ow_lines = format!(
            "{}\n{}\n",
            json!({
                "id": "console-word-2", "at": console_ts, "speaker": "owner", "speaker_by": "console",
                "device": "device", "seat": Value::Null, "session": Value::Null, "to": "seat-a",
                "text": "updated instruction from console after precompact"
            }),
            json!({
                "id": "other-seat-word-9", "at": console_ts, "speaker": "owner", "speaker_by": "console",
                "device": "device", "seat": Value::Null, "session": Value::Null, "to": "seat-b",
                "text": "must not leak to another seat"
            }),
        );
        fs::write(&ow_path, ow_lines).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("powercompact.enabled".into(), json!(true));
        settings.insert("quote_check.record_file".into(), json!(ow_path.to_string_lossy()));
        let mut environ = BTreeMap::new();
        environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
        let payload: Map<String, Value> = serde_json::from_value(json!({
            "source": "compact", "session_id": session, "transcript_path": tx.to_string_lossy(),
        })).unwrap();
        let caller = super::CallerSeat::Seat(Some("seat-a".into()));

        let got = fold_carry(
            &dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(now_s), &[], None,
        ).unwrap().expect("fold_carry returns Carried");
        let _ = fs::remove_dir_all(&dir);

        assert!(
            got.text.contains("console-word-2") && got.text.contains("updated instruction from console after precompact"),
            "post-PreCompact console owner word missing from carry: {}", got.text
        );
        assert!(got.text.contains("earlier directive before precompact"), "pre-existing owner word dropped: {}", got.text);
        assert!(
            !got.text.contains("other-seat-word-9") && !got.text.contains("must not leak to another seat"),
            "other seat's console word leaked into carry: {}", got.text
        );
        let score = got.score.expect("score effect staged");
        assert_eq!(score.args["row"]["fidelity"]["owner_words_total"], json!(2), "score args: {:?}", score.args);
    }

    #[test]
    fn fold_carry_finds_its_own_compaction_after_a_rename() {
        let dir = std::env::temp_dir().join(format!("g5-fold-renamed-{}-{}", std::process::id(), now()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();
        let session = "sess-renamed-midway";
        let tx = dir.join(format!("{session}.jsonl"));
        let pre_line = format!("{}\n", json!({"type": "user", "message": {"content": "warmup"}}));
        let pre_len = pre_line.len() as u64;
        fs::write(&tx, format!("{pre_line}{}\n", json!({"type": "system", "subtype": "compact_boundary"}))).unwrap();
        let meta = fs::metadata(&tx).unwrap();
        let (at, attempt) = (format!("{}", now().floor() - 1800.0), "att-renamed");
        let manifest = json!({
            "session_id": session, "seat": "seat-a", "compact_epoch": at, "carry_attempt": attempt,
            "witness_sha": witness_sha(session, &at, attempt, pre_len), "transcript_size": pre_len,
            "transcript_path": tx.to_string_lossy(),
            "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": sha256_hex(pre_line.as_bytes())},
            "captured_at": now() - 1800.0,
            "owner_words": [{"id": "kept-word-1", "ts": "2026-12-25T08:00:00Z", "text": "keep the old name's work"}],
            "relayed_directives": [], "open_obligations": [], "live_workers": [], "recent_tail": [], "tail_window_s": 0
        });
        fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();
        let entry = |session: &str| json!({"precompact": {
            "session": session, "at": at, "carry_attempt": attempt,
            "transcript_len": pre_len, "transcript_ino": meta.ino(), "transcript_dev": meta.dev()
        }});
        fs::write(dir.join(".state/actors.json"), json!({
            "by_name": {"seat-a": "one", "seat-b": "one"},
            "actors": {"one": {"canonical_name": "seat-b", "aliases": ["seat-a"]}}
        }).to_string()).unwrap();
        let settings = BTreeMap::from([("powercompact.enabled".to_string(), json!(true))]);
        let environ = BTreeMap::from([("FLEET_POWER_COMPACT".to_string(), "1".to_string())]);
        let payload: Map<String, Value> = serde_json::from_value(json!({
            "source": "compact", "session_id": session, "transcript_path": tx.to_string_lossy(),
        })).unwrap();
        let carry = |resume: Value| {
            fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();
            let caller = super::CallerSeat::Seat(Some("seat-b".into()));
            fold_carry(&dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(now()), &[], None)
                .unwrap().expect("a fold answers").text
        };
        // Another session's entry is never taken, under the old name or any other.
        let other = carry(json!({"seat-a": entry("sess-of-another"), "seat-b": entry("sess-of-another-2")}));
        assert!(other.contains("missing-precompact-witness") && !other.contains("kept-word-1"), "{other}");
        let own = carry(json!({"seat-a": entry(session), "seat-b": entry("sess-of-another")}));
        assert!(own.contains("kept-word-1") && !own.contains("INCOMPLETE"), "{own}");
        let _ = fs::remove_dir_all(&dir);
    }
}
