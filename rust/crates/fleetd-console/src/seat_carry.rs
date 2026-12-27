
use crate::backing::{open_read, read_bounded_unheld, settled_file_stamp, FileStamp, ReadError};
use crate::seat_card::{badge, badge_standing, read_json_doc, regular_file_present, str_opt};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const CARRY_WINDOW_S: f64 = 24.0 * 3600.0;
const PLUGIN_MATCH_WINDOW_S: f64 = 120.0;
const CARRY_SCORES_TAIL_BYTES: usize = 4 << 20;
const CARRY_TAIL_PROBE_BYTES: usize = 64;
const CARRY_OPTIN_CACHE_MAX: usize = 16;
const CARRY_SCORES_CACHE_MAX: usize = 16;

#[derive(Clone, Debug)]
struct CarryScore {
    scored_at: f64,
    session_id: String,
    status: String,
    reason: String,
    owner_kept: u64,
    owner_total: u64,
    owner_drop: bool,
    over_budget: bool,
    safety_bad: bool,
    /// The row holds both owner-word counts: without them 0/0 is no reading.
    counted: bool,
}

type OptinResult = Option<Result<BTreeMap<String, Value>, String>>;

#[derive(Clone)]
struct CachedScores {
    tick: u64,
    stamp: FileStamp,
    cursor_end: u64,
    tail_probe: Vec<u8>,
    by_seat: HashMap<String, CarryScore>,
    by_session: HashMap<String, CarryScore>,
}

#[derive(Default)]
struct CarryCache {
    tick: u64,
    optin: HashMap<(PathBuf, usize), (u64, FileStamp, OptinResult)>,
    scores: HashMap<PathBuf, CachedScores>,
}

static CARRY_CACHE: OnceLock<Mutex<CarryCache>> = OnceLock::new();

fn carry_cache() -> &'static Mutex<CarryCache> {
    CARRY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let bound = CARRY_OPTIN_CACHE_MAX + CARRY_SCORES_CACHE_MAX;
            let r = Reading::new(
                "console.seat_carry.cache",
                "seat_carry.rs:CARRY_CACHE",
                "stat- and append-keyed parsed powercompact opt-in and scores summary cache",
            )
            .bound(bound);
            let Some(held) = CARRY_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .scores
                    .values()
                    .map(|s| ((s.by_seat.len() + s.by_session.len()) * 160 + s.tail_probe.len() + 128) as u64)
                    .sum::<u64>()
                    + (c.optin.len() as u64) * 512;
                r.entries(c.optin.len() + c.scores.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(CarryCache::default())
    })
}

fn fold_score_lines(
    slice: &[u8],
    by_seat: &mut HashMap<String, CarryScore>,
    by_session: &mut HashMap<String, CarryScore>,
) {
    for line in slice.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(scored_at) = obj.get("scored_at").and_then(Value::as_f64).filter(|t| t.is_finite()) else {
            continue;
        };
        let fid = obj.get("fidelity").and_then(Value::as_object);
        let owner_kept = fid.and_then(|f| f.get("owner_words_kept")).and_then(Value::as_u64).unwrap_or(0);
        let owner_total = fid.and_then(|f| f.get("owner_words_total")).and_then(Value::as_u64).unwrap_or(0);
        let safety = obj.get("safety").and_then(Value::as_object);
        let over_budget = safety.and_then(|s| s.get("over_budget")).and_then(Value::as_bool).unwrap_or(false);
        let witness_ok = safety.and_then(|s| s.get("witness_verified")).and_then(Value::as_bool).unwrap_or(true);
        let score = CarryScore {
            scored_at,
            session_id: str_opt(&obj, "session_id").unwrap_or("").to_owned(),
            status: obj.get("status").and_then(Value::as_str).unwrap_or("").to_owned(),
            reason: obj.get("reason").and_then(Value::as_str).unwrap_or("").to_owned(),
            owner_kept,
            owner_total,
            owner_drop: owner_kept < owner_total,
            over_budget,
            safety_bad: over_budget || !witness_ok,
            counted: ["owner_words_kept", "owner_words_total"]
                .iter()
                .all(|k| fid.and_then(|f| f.get(*k)).is_some_and(Value::is_u64)),
        };
        if let Some(seat) = str_opt(&obj, "seat") {
            if by_seat.get(seat).is_none_or(|prev| score.scored_at > prev.scored_at) {
                by_seat.insert(seat.to_owned(), score.clone());
            }
        }
        if let Some(sid) = str_opt(&obj, "session_id") {
            if by_session.get(sid).is_none_or(|prev| score.scored_at > prev.scored_at) {
                by_session.insert(sid.to_owned(), score);
            }
        }
    }
}

fn read_optin_cached(global_dir: &Path, optin_path: &Path, max_bytes: usize) -> OptinResult {
    let key = (optin_path.to_path_buf(), max_bytes);
    let stamp = settled_file_stamp(optin_path);
    if let Some(st) = stamp {
        if let Ok(mut c) = carry_cache().lock() {
            if c.optin.get(&key).is_some_and(|(_, s, _)| *s == st) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.optin.get_mut(&key) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let parsed: OptinResult = match read_bounded_unheld(optin_path, max_bytes) {
        Ok(bytes) => Some(match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(_) | Value::Array(_)) => fleetd_seats::carryoptin::optin_entries(global_dir, &bytes)
                .map_err(|e| format!("{}: {e}", optin_path.display())),
            Ok(_) => Err(format!("{} is not a JSON object or array", optin_path.display())),
            Err(e) => Err(format!("{} invalid JSON: {e}", optin_path.display())),
        }),
        Err(ReadError::NotFound) => None,
        Err(ReadError::TooLarge) => Some(Err(format!("{} exceeds {max_bytes} byte bound", optin_path.display()))),
        Err(ReadError::Io(e)) if e.contains("not a regular file") => {
            Some(Err(format!("{} is not a regular file", optin_path.display())))
        }
        Err(e) => Some(Err(format!("read {}: {e}", optin_path.display()))),
    };
    if let Some(st) = stamp {
        if settled_file_stamp(optin_path) == Some(st) {
            if let Ok(mut c) = carry_cache().lock() {
                if !c.optin.contains_key(&key) {
                    while c.optin.len() >= CARRY_OPTIN_CACHE_MAX {
                        let Some(oldest) = c.optin.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                            break;
                        };
                        c.optin.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.optin.insert(key, (tick, st, parsed.clone()));
            }
        }
    }
    parsed
}

fn read_scores_cached(path: &Path) -> Option<(HashMap<String, CarryScore>, HashMap<String, CarryScore>)> {
    let pre = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            let (st, settled) = fleetd_infra::filecache::meta_stamp(&m);
            if settled {
                if let Ok(mut c) = carry_cache().lock() {
                    if c.scores.get(path).is_some_and(|e| e.stamp == st) {
                        c.tick = c.tick.wrapping_add(1);
                        let tick = c.tick;
                        if let Some(e) = c.scores.get_mut(path) {
                            e.tick = tick;
                            return Some((e.by_seat.clone(), e.by_session.clone()));
                        }
                    }
                }
            }
            Some(st)
        }
        _ => {
            if let Ok(mut c) = carry_cache().lock() {
                c.scores.remove(path);
            }
            return None;
        }
    };

    let prev = carry_cache().lock().ok().and_then(|c| c.scores.get(path).cloned());
    let mut file = match open_read(path) {
        Ok(f) => f,
        Err(_) => {
            if let Ok(mut c) = carry_cache().lock() {
                c.scores.remove(path);
            }
            return None;
        }
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let (post_stamp, _) = fleetd_infra::filecache::meta_stamp(&meta);

    // Incremental append fast path on same (dev, ino): verify 64-byte boundary probe and parse only appended bytes.
    if let Some(mut entry) = prev {
        let probe_len = entry.tail_probe.len();
        let same_inode = entry.stamp.dev == post_stamp.dev && entry.stamp.ino == post_stamp.ino;
        if same_inode
            && len == entry.stamp.len
            && post_stamp == entry.stamp
            && probe_len > 0
            && entry.cursor_end >= probe_len as u64
        {
            let mut probe = vec![0u8; probe_len];
            if file.seek(SeekFrom::Start(entry.cursor_end - probe_len as u64)).is_ok()
                && file.read_exact(&mut probe).is_ok()
                && probe == entry.tail_probe
            {
                return Some((entry.by_seat, entry.by_session));
            }
        } else if same_inode
            && len > entry.cursor_end
            && len - entry.cursor_end <= CARRY_SCORES_TAIL_BYTES as u64
            && probe_len > 0
            && entry.cursor_end >= probe_len as u64
        {
            let read_start = entry.cursor_end - probe_len as u64;
            if let Ok(need) = usize::try_from(len - read_start) {
                let mut patch = vec![0u8; need];
                if file.seek(SeekFrom::Start(read_start)).is_ok()
                    && file.read_exact(&mut patch).is_ok()
                    && patch[..probe_len] == entry.tail_probe[..]
                {
                    let appended = &patch[probe_len..];
                    let complete_end = appended.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                    let complete = &appended[..complete_end];
                    fold_score_lines(complete, &mut entry.by_seat, &mut entry.by_session);
                    let mut view_seat = entry.by_seat.clone();
                    let mut view_sess = entry.by_session.clone();
                    if complete_end < appended.len() {
                        fold_score_lines(&appended[complete_end..], &mut view_seat, &mut view_sess);
                    }
                    let new_cursor = entry.cursor_end + complete_end as u64;
                    let new_probe = if complete_end == 0 {
                        entry.tail_probe
                    } else {
                        let plen = (new_cursor as usize).min(CARRY_TAIL_PROBE_BYTES);
                        let mut pbuf = vec![0u8; plen];
                        if file.seek(SeekFrom::Start(new_cursor - plen as u64)).is_ok()
                            && file.read_exact(&mut pbuf).is_ok()
                        {
                            pbuf
                        } else {
                            Vec::new()
                        }
                    };
                    if fs::symlink_metadata(path)
                        .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == post_stamp)
                    {
                        entry.stamp = post_stamp;
                        entry.cursor_end = new_cursor;
                        entry.tail_probe = new_probe;
                        store_scores_entry(path.to_path_buf(), entry);
                    }
                    return Some((view_seat, view_sess));
                }
            }
        }
    }

    let start = len.saturating_sub(CARRY_SCORES_TAIL_BYTES as u64);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut raw = Vec::new();
    (&file).take(CARRY_SCORES_TAIL_BYTES as u64 + 1).read_to_end(&mut raw).ok()?;
    if raw.len() > CARRY_SCORES_TAIL_BYTES {
        raw.truncate(CARRY_SCORES_TAIL_BYTES);
    }
    if raw.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed_range(&file, start, raw.len() as u64);
    }
    let slice_start = if start > 0 {
        match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => raw.len(),
        }
    } else {
        0
    };
    let slice = &raw[slice_start..];
    let complete_end_rel = slice.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut by_seat = HashMap::new();
    let mut by_session = HashMap::new();
    fold_score_lines(&slice[..complete_end_rel], &mut by_seat, &mut by_session);
    let mut view_seat = by_seat.clone();
    let mut view_sess = by_session.clone();
    if complete_end_rel < slice.len() {
        fold_score_lines(&slice[complete_end_rel..], &mut view_seat, &mut view_sess);
    }
    let complete_abs_in_raw = slice_start + complete_end_rel;
    let cursor_end = start + complete_abs_in_raw as u64;
    let plen = complete_abs_in_raw.min(CARRY_TAIL_PROBE_BYTES);
    let tail_probe = raw[complete_abs_in_raw - plen..complete_abs_in_raw].to_vec();
    if pre == Some(post_stamp)
        && fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == post_stamp)
    {
        store_scores_entry(
            path.to_path_buf(),
            CachedScores {
                tick: 0,
                stamp: post_stamp,
                cursor_end,
                tail_probe,
                by_seat,
                by_session,
            },
        );
    }
    Some((view_seat, view_sess))
}

fn store_scores_entry(path: PathBuf, mut entry: CachedScores) {
    if let Ok(mut c) = carry_cache().lock() {
        if !c.scores.contains_key(&path) {
            while c.scores.len() >= CARRY_SCORES_CACHE_MAX {
                let Some(oldest) = c.scores.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                    break;
                };
                c.scores.remove(&oldest);
            }
        }
        c.tick = c.tick.wrapping_add(1);
        entry.tick = c.tick;
        c.scores.insert(path, entry);
    }
}

/// Shared read-only snapshot of `_global/.state/powercompact` and `scores.jsonl`, loaded ONCE per
/// `read_seats_with_walk` pass so 43+ agents never re-parse `optin-seats.json` or `scores.jsonl`.
#[derive(Clone, Debug, Default)]
pub(crate) struct CarrySnapshot {
    pub(crate) pc_dir: PathBuf,
    pub(crate) store_present: bool,
    /// The opt-in file's entries by current name, false/null kept (the one rule reads them); absent file: None.
    pub(crate) optin: Option<Result<BTreeMap<String, Value>, String>>,
    scores_by_seat: HashMap<String, CarryScore>,
    scores_by_session: HashMap<String, CarryScore>,
    pub(crate) now: f64,
}

impl CarrySnapshot {
    pub(crate) fn load(state_root: &Path, global_dir: &Path, max_bytes: usize, now: f64) -> Self {
        let pc_dir = global_dir.join(".state/powercompact");
        let store_present = fs::symlink_metadata(&pc_dir).is_ok_and(|m| m.is_dir());
        let optin_path = pc_dir.join("optin-seats.json");
        let optin = read_optin_cached(global_dir, &optin_path, max_bytes);

        let mut scores_by_seat: HashMap<String, CarryScore> = HashMap::new();
        let mut scores_by_session: HashMap<String, CarryScore> = HashMap::new();
        let since = now - CARRY_WINDOW_S;
        let candidates = [
            state_root.join(".state/powercompact/scores.jsonl"),
            global_dir.join("fleetd-front/.state/powercompact/scores.jsonl"),
            pc_dir.join("scores.jsonl"),
        ];
        for path in candidates {
            let Some((raw_seat, raw_sess)) = read_scores_cached(&path) else { continue };
            for (seat, score) in raw_seat {
                if score.scored_at >= since {
                    scores_by_seat.insert(seat, score);
                }
            }
            for (sid, score) in raw_sess {
                if score.scored_at >= since {
                    scores_by_session.insert(sid, score);
                }
            }
            if !scores_by_seat.is_empty() || !scores_by_session.is_empty() {
                break;
            }
        }

        Self { pc_dir, store_present, optin, scores_by_seat, scores_by_session, now }
    }
}

/// The daily compaction check's record (fleetd-hooks powercompact/check.rs) as the Agents page shows it: its state, time,
/// line of counts and the agents that lost something. No record, or one that does not read, is unknown.
pub(crate) fn daily_check(state_root: &Path, max_bytes: usize) -> Value {
    match read_json_doc(&state_root.join(".state/powercompact/check.json"), max_bytes) {
        Ok(Some(doc)) => {
            let hurt: std::collections::BTreeSet<&str> = doc
                .get("findings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|f| f["state"] == "bad" || f["tell"] == true)
                .filter_map(|f| f["seat"].as_str())
                .collect();
            json!({"state": doc.get("state"), "at": doc.get("at"), "late_after": doc.get("late_after"), "line": doc.get("line"), "seats": doc.get("seats"), "agents": hurt})
        }
        Ok(None) => json!({"state": "unknown", "line": "it has not run yet"}),
        Err(why) => json!({"state": "unknown", "line": format!("its record does not read: {why}")}),
    }
}

fn badge_aged_status(color: &str, detail: impl Into<String>, status: impl Into<String>, age_s: Option<u64>) -> Value {
    match age_s {
        Some(a) => json!({"color": color, "detail": detail.into(), "status": status.into(), "age_s": a}),
        None => json!({"color": color, "detail": detail.into(), "status": status.into()}),
    }
}

fn badge_aged(color: &str, detail: impl Into<String>, age_s: Option<u64>) -> Value {
    match age_s {
        Some(a) => json!({"color": color, "detail": detail.into(), "age_s": a}),
        None => badge(color, detail),
    }
}

fn badge_carry_na(detail: impl Into<String>) -> Value {
    json!({"color": "green", "detail": detail.into(), "standing": true, "absent": true})
}

fn carry_safe_session(sid: &str) -> bool {
    (1..=128).contains(&sid.len())
        && sid != "."
        && sid != ".."
        && sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn file_age_s(path: &Path, now: f64) -> Option<u64> {
    let mt = fs::symlink_metadata(path).ok()?.modified().ok()?;
    let at = mt.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    (now.is_finite() && at.is_finite()).then(|| (now - at).max(0.0) as u64)
}

fn state_is_down_intent(state: &str) -> bool {
    ["asleep", "paused", "unattended", "parked", "saved only", "retired", "archived", "gone"]
        .iter()
        .any(|s| state.trim().eq_ignore_ascii_case(s))
}

/// Real Memory carry verdict: - red: last compaction missed (or owner words dropped / unsafe), corrupt/symlinked carry file, or a Claude harness seat not opted in to power-compaction; - yellow (amber): degraded (one path only — hook delivered while carry plugin missed, or carry plugin delivered full owner words inline while hook carry was incomplete), or opted in with no carry file written for this live session yet; - green: last compaction delivered, or opted in with a live carry file for this session; - unknown (faint): powercompact store not read; - green + standing (N/A, does not apply): the seat's harness has no memory carry mechanism.
pub(crate) fn eval_carry(
    seat: &str,
    rec: &Map<String, Value>,
    state: &str,
    snap: &CarrySnapshot,
    max_bytes: usize,
) -> Value {
    let sid = str_opt(rec, "session").filter(|s| carry_safe_session(s));
    let optin_state = match &snap.optin {
        Some(Ok(map)) => Ok(Some(map)),
        Some(Err(why)) => Err(why.clone()),
        None => Ok(None),
    };
    if let Err(why) = optin_state {
        return badge("red", format!("memory carry opt-in unreadable: {why}"));
    }
    let optin_map = optin_state.unwrap_or(None);

    let mut plugin_miss: Option<(String, Option<u64>, Option<f64>)> = None;
    let mut plugin_delivered: Option<(u64, u64, f64)> = None;
    let mut carry_file_age: Option<u64> = None;
    let mut consumed_age: Option<u64> = None;
    if let Some(sid) = sid {
        let plugin_path = snap.pc_dir.join(format!("{sid}.carry.plugin.json"));
        match read_json_doc(&plugin_path, max_bytes) {
            Ok(Some(doc)) => {
                let miss = str_opt(&doc, "miss").unwrap_or("");
                let skipped = str_opt(&doc, "skipped").unwrap_or("");
                let at_s = doc
                    .get("at")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite())
                    .map(|ms| if ms >= 1e12 { ms / 1000.0 } else { ms });
                let age = at_s.map(|t| (snap.now - t).max(0.0) as u64);
                let fresh = age.is_none_or(|a| (a as f64) <= CARRY_WINDOW_S);
                if fresh && !miss.is_empty() {
                    plugin_miss = Some((miss.chars().take(120).collect(), age, at_s));
                } else if fresh && miss.is_empty() && skipped.is_empty() {
                    let same_session = doc.get("session").and_then(Value::as_str).is_none_or(|s| s == sid);
                    let carry_cut = doc.get("carry_cut").and_then(Value::as_bool);
                    let inline = doc.get("owner_words_inline").and_then(Value::as_u64);
                    let total = doc.get("owner_words_total").and_then(Value::as_u64);
                    if let (true, Some(false), Some(inline), Some(total), Some(at)) =
                        (same_session, carry_cut, inline, total, at_s)
                    {
                        if total > 0 && inline >= total {
                            plugin_delivered = Some((inline, total, at));
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry plugin unreadable: {why}")),
        }
        let full_path = snap.pc_dir.join(format!("{sid}.fallback.carry.full.txt"));
        match regular_file_present(&full_path) {
            Ok(true) => {
                if fs::symlink_metadata(&full_path).is_ok_and(|m| m.len() > 0) {
                    carry_file_age = file_age_s(&full_path, snap.now);
                }
            }
            Ok(false) => {}
            Err(why) => return badge("red", format!("memory file unreadable: {why}")),
        }
        let manifest_path = snap.pc_dir.join(format!("{sid}.manifest.json"));
        match read_json_doc(&manifest_path, max_bytes) {
            Ok(Some(_)) => {
                if carry_file_age.is_none() {
                    carry_file_age = file_age_s(&manifest_path, snap.now);
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry manifest unreadable: {why}")),
        }
        let consumed_path = snap.pc_dir.join(format!("{sid}.consumed.json"));
        match read_json_doc(&consumed_path, max_bytes) {
            Ok(Some(doc)) => {
                if doc.get("seen").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                    consumed_age = file_age_s(&consumed_path, snap.now);
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry consumed unreadable: {why}")),
        }
    }

    let score = snap
        .scores_by_seat
        .get(seat)
        .or_else(|| sid.and_then(|s| snap.scores_by_session.get(s)));
    if let Some(sc) = score {
        let age = Some((snap.now - sc.scored_at).max(0.0) as u64);
        let status_ok = matches!(sc.status.as_str(), "ok" | "stale");
        if !status_ok || sc.owner_drop || sc.safety_bad {
            let same_session = sid.is_some_and(|s| sc.session_id.is_empty() || sc.session_id == s);
            if sc.status == "incomplete" && !sc.over_budget && same_session {
                if let Some((inline, total, plugin_at)) = plugin_delivered {
                    if (sc.scored_at - plugin_at).abs() <= PLUGIN_MATCH_WINDOW_S {
                        let reason = if sc.reason.is_empty() { "dropped" } else { &sc.reason };
                        return badge_aged(
                            "yellow",
                            format!(
                                "one path only: memory carry plugin delivered ({inline}/{total} owner words), hook carry incomplete ({reason})",
                            ),
                            age,
                        );
                    }
                }
            }
            return badge_aged(
                "red",
                format!(
                    "last compaction missed: score {} ({}), owner words {}/{}",
                    if sc.status.is_empty() { "unknown" } else { &sc.status },
                    if sc.reason.is_empty() { "dropped" } else { &sc.reason },
                    sc.owner_kept,
                    sc.owner_total,
                ),
                age,
            );
        }
        if let Some((miss, _, miss_at)) = plugin_miss {
            if miss_at.is_none_or(|t| t + 60.0 >= sc.scored_at) {
                return badge_aged(
                    "yellow",
                    format!(
                        "one path only: hook delivered ({}/{} owner words), memory carry plugin missed ({miss})",
                        sc.owner_kept, sc.owner_total,
                    ),
                    age,
                );
            }
        }
        if !sc.counted {
            return badge_aged("unknown", "last compaction's score holds no count of the owner's messages", age);
        }
        return badge_aged_status(
            "green",
            format!(
                "last compaction delivered ({}, owner words {}/{})",
                sc.status, sc.owner_kept, sc.owner_total,
            ),
            format!("{} of {} kept", sc.owner_kept, sc.owner_total),
            age,
        );
    }

    if let Some((miss, age, _)) = plugin_miss {
        return badge_aged("yellow", format!("memory carry plugin missed ({miss})"), age);
    }

    // THE ONE RULE (fleetd_seats::carryoptin::power_compact): a Claude-harness seat carries by default; the opt-in
    // file's entry only overrides (false/null opts out; any other entry opts in; a non-Claude harness by entry only).
    let optin = optin_map.map(|map| (fleetd_seats::carryoptin::entry_for(map, seat), fleetd_seats::carryoptin::harness_of(rec)));
    if let Some((entry, harness)) = optin {
        // An explicit opt-out reads "opted out" (yellow), never red, whatever the seat's state.
        if fleetd_seats::carryoptin::entry_override(entry) == Some(false) {
            return badge_standing("opted out of memory carry (optin-seats.json)");
        }
        if fleetd_seats::carryoptin::power_compact(entry, harness.as_deref()) {
            if let Some(age) = carry_file_age {
                return badge_aged_status("green", "opted in; memory file ready for this session", "memory file ready", Some(age));
            }
            if let Some(age) = consumed_age {
                return badge_aged_status("green", "opted in; memory carry consumed", "memory carry consumed", Some(age));
            }
            if state_is_down_intent(state) {
                return badge("unknown", "opted in; no memory file for a live session");
            }
            return badge_standing("opted in; no memory file written for this session yet");
        }
        return badge_carry_na("does not apply: this harness has no memory carry mechanism");
    }

    if let Some(age) = carry_file_age {
        return badge_aged_status("green", "memory file ready for this session", "memory file ready", Some(age));
    }
    if let Some(age) = consumed_age {
        return badge_aged_status("green", "memory carry consumed", "memory carry consumed", Some(age));
    }

    match rec.get("carry") {
        Some(Value::Bool(true)) => return badge("green", "memory carry enabled"),
        Some(Value::Bool(false)) => return badge("red", "memory carry disabled"),
        Some(Value::Object(m)) if !m.is_empty() => return badge("green", "memory carry present"),
        Some(Value::String(s)) => {
            let low = s.trim().to_ascii_lowercase();
            if low.is_empty() || matches!(low.as_str(), "missing" | "missed" | "broken" | "error") {
                return badge("red", format!("memory carry {low}"));
            }
            if low == "degraded" {
                return badge("yellow", "memory carry degraded");
            }
            return badge("green", s.trim());
        }
        _ => {}
    }

    let default_carries = fleetd_seats::carryoptin::power_compact(None, fleetd_seats::carryoptin::harness_of(rec).as_deref());
    if snap.store_present {
        // No opt-in file written: the one rule still applies (a Claude-harness seat carries by default).
        if default_carries {
            if state_is_down_intent(state) {
                badge("unknown", "opted in; no memory file for a live session")
            } else {
                badge_standing("opted in; no memory file written for this session yet")
            }
        } else {
            badge_carry_na("does not apply: this harness has no memory carry mechanism")
        }
    } else if !default_carries && str_opt(rec, "harness").is_some() {
        badge_carry_na("does not apply: this harness has no memory carry mechanism")
    } else {
        badge("unknown", "not read: power-compact store absent")
    }
}

#[cfg(test)]
mod carry_default_teeth {
    use super::*;

    #[test]
    fn claude_seat_is_power_compact_by_default_console_badge() {
        let root = std::env::temp_dir().join(format!("g5-console-carry-default-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let optin = global.join(".state/powercompact/optin-seats.json");
        let rec = |harness: &str| json!({"harness": harness}).as_object().cloned().unwrap();
        let mut wrong = Vec::new();
        for (label, written) in [("file names others", true), ("file absent", false)] {
            if written { fs::write(&optin, json!({"quill-out": false, "someone-else": true}).to_string()).unwrap(); }
            else { let _ = fs::remove_file(&optin); }
            let snap = CarrySnapshot::load(&state_root, &global, 1 << 20, 1.8e9);
            let read = |seat: &str, harness: &str| {
                let b = eval_carry(seat, &rec(harness), "Working", &snap, 1 << 20);
                (b["color"].as_str().unwrap_or("").to_owned(), b["detail"].as_str().unwrap_or("").to_owned())
            };
            for (seat, harness) in [("quill-native", "claude-native"), ("quill-proxy", "claude-proxy")] {
                let (color, detail) = read(seat, harness);
                if color == "red" || detail.contains("not opted in") || detail.contains("opted out") {
                    wrong.push(format!("{label}: {seat} ({harness}) reads {color} {detail:?}, want power-compact by default"));
                }
            }
            if written {
                let (color, detail) = read("quill-out", "claude-native");
                if color != "yellow" || !detail.contains("opted out") {
                    wrong.push(format!("{label}: quill-out (false) reads {color} {detail:?}, want yellow \"opted out\""));
                }
            }
            let (color, detail) = read("quill-vendor", "vendor-cli");
            if color != "green" || !detail.contains("does not apply") { wrong.push(format!("{label}: quill-vendor (vendor-cli) reads {color} {detail:?}, want green \"does not apply\"")); }
        }
        let _ = fs::remove_dir_all(&root);
        assert!(wrong.is_empty(), "a Claude seat needs no opt-in; only false opts out: {wrong:#?}");
    }

    #[test]
    fn case_insensitive_opt_out_applies_to_claude_seat_console_badge() {
        let root = std::env::temp_dir().join(format!("g5-console-carry-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(global.join(".state/powercompact/optin-seats.json"), json!({"QUILL-CASE-OUT": false}).to_string()).unwrap();
        let snap = CarrySnapshot::load(&state_root, &global, 1 << 20, 1.8e9);
        let rec = json!({"harness": "claude-native"}).as_object().cloned().unwrap();
        let b = eval_carry("quill-case-out", &rec, "Working", &snap, 1 << 20);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(b["color"], "yellow", "case-insensitive false must opt out: {b}");
        assert!(b["detail"].as_str().unwrap_or("").contains("opted out"), "case-insensitive false must read opted out: {b}");
    }

    /// danger: stuck: CarrySnapshot::load pins 4+ MiB raw scores.jsonl in FILE_CACHE and reparses every JSONL line on every /seats build
    #[cfg(target_os = "linux")]
    #[test]
    fn carry_snapshot_caches_parsed_scores_without_pinning_file_cache_and_invalidates_on_append() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-console-carry-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let pc_dir = global.join(".state/powercompact");
        fs::create_dir_all(&pc_dir).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let now = 1_798_200_000.0;

        fs::write(pc_dir.join("optin-seats.json"), json!({"seat-optout": false}).to_string()).unwrap();
        let scores_path = pc_dir.join("scores.jsonl");
        let mut buf = String::with_capacity(2_600_000);
        for i in 0..4500 {
            let row = json!({
                "seat": format!("seat-{}", i % 20),
                "session_id": format!("sess-{}", i % 20),
                "scored_at": now - 7200.0 + (i as f64),
                "status": "ok",
                "fidelity": {"owner_words_kept": 4, "owner_words_total": 4},
                "safety": {"over_budget": false, "witness_verified": true},
                "pad": "c".repeat(420),
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
        }
        fs::write(&scores_path, buf.as_bytes()).unwrap();
        assert!(buf.len() > 2 * 1024 * 1024);

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let cold = CarrySnapshot::load(&state_root, &global, 1 << 20, now);
        let rec = json!({"harness": "claude-native"}).as_object().cloned().unwrap();
        let b0 = eval_carry("seat-0", &rec, "Working", &cold, 1 << 20);
        assert_eq!(b0["color"], "green", "{b0}");
        assert!(
            !crate::backing::file_cache_contains(&scores_path),
            "CarrySnapshot::load must not pin multi-MiB raw scores.jsonl in FILE_CACHE"
        );
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "console.seat_carry.cache"),
            "console.seat_carry.cache must be registered in fleetd_infra::heap::registered()"
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..16 {
            let warm = CarrySnapshot::load(&state_root, &global, 1 << 20, now);
            let bw = eval_carry("seat-0", &rec, "Working", &warm, 1 << 20);
            assert_eq!(bw, b0);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(warm_rchar < 16 * 1024, "16 warm CarrySnapshot::load calls read {warm_rchar} B (expected < 16 KiB)");

        // Query-time 24h window expiry without re-reading disk.
        let expired = CarrySnapshot::load(&state_root, &global, 1 << 20, now + CARRY_WINDOW_S + 3600.0);
        assert!(expired.scores_by_seat.is_empty(), "scores past 24h must expire at query time");

        // Append invalidates immediately and picks up the new failure score.
        let mut f = fs::OpenOptions::new().append(true).open(&scores_path).unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "seat": "seat-0",
                "session_id": "sess-0",
                "scored_at": now + 10.0,
                "status": "missed",
                "reason": "dropped",
                "fidelity": {"owner_words_kept": 0, "owner_words_total": 4},
                "safety": {"over_budget": false, "witness_verified": true}
            })
        )
        .unwrap();
        drop(f);
        let updated = CarrySnapshot::load(&state_root, &global, 1 << 20, now + 15.0);
        let b1 = eval_carry("seat-0", &rec, "Working", &updated, 1 << 20);
        assert_eq!(b1["color"], "red", "appended missed score must turn carry badge red: {b1}");
        let _ = fs::remove_dir_all(&root);
    }
}
