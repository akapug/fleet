//! The live readings behind duty 2's seat-health Tick (`healthtick`) and duty 13's seat doctor: gen3
//! `fleetd/bones/seathealthread.py` `Reader`'s I/O, bound as gen3 `fleetd/bones/live.py` binds it (`aside`, `ended`;
//! hotfix `b28fb91e2066`). The decision ladders are `health`'s; this module reads what they take.
//!
//! The other three sensors' I/O is here too: the hold (gen3 `Seats.hold`), the fold receipt and whether the seat runs on
//! it (gen3 `foldresume.read_transition`, live.py `live_fold`), and the hang sensor's two /proc reads a seat a pass
//! (gen3 209688a8 `main_thread`, `thread_sample`, `Reader.hang_reading`).
//!
//! `ApiFold` is the api sensor's fold over `<fleet global>/proxy-usage.jsonl` (gen3 `Reader._api` with its
//! `foldcheckpoint`), on `fleetd_infra::ledger_resume`: a cursor (device, inode, offset and the hashes of the ledger's
//! head and of the bytes before the offset) held for the reader's life and saved with the fold's rows as a checkpoint
//! (`<global>/.state/capacity-board/seat-health-api-fold.ckpt`, every `bones.seathealth.checkpoint_every_s`), so a tick
//! and a restart each read only the bytes the ledger gained. A fold with no cursor to resume (no checkpoint, a replaced or
//! rewritten ledger, a ledger that was absent at the last read) starts at the window's first row by bisection (gen3
//! `proxyusage.seek_offset`), never at byte 0: 12-07 a staging front read the 2,150 MB ledger whole on the bones clock
//! when it appeared after the first read. A receipted head trim (gcretain) rebases the cursor instead of reading again.
//! The proxy-dead wall (`fleetd_planner::proxywall`) folds the same rows through the same checkpoint shape.

use crate::health::{ledger_reading, turn_reading, ApiReading, ApiRow, ApiState, FoldReceipt, LedgerInput};
use crate::record::{archive_live, archive_phrase};
use std::collections::{BTreeMap, BTreeSet};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, Checkpoint, LedgerCursor};
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_COUNTERS_BYTES: u64 = 1 << 20;
const CALL_EDGES: i64 = 2;
/// Race-safety settle window for stat-keyed file caches (matches `duty/settings.rs` `SETTINGS_RACY_S`):
/// files whose mtime or ctime is younger than this are read straight from disk so same-second edits
/// never serve stale cached values.
const STAT_RACY_S: f64 = 2.0;

pub(crate) type FileStamp = (u64, u64, u64, u32, i128, i128);

fn file_stat(path: &Path, now: f64) -> Option<(FileStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now.is_finite() && now - changed >= STAT_RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

fn wall_now() -> f64 {
    fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)
}

/// Instance-owned, stat-keyed bounded file cache shared by seat-clock ticks (`seat-health`,
/// `seat-harness`, `seat-memory`). Entries are validated against `(dev, ino, size, mode, mtime_ns,
/// ctime_ns)` plus a `STAT_RACY_S` settle guard, never cache non-regular files, symlinks, or read
/// errors (preserving fail-closed UNKNOWN semantics), and are pruned to the active key set each pass.
#[derive(Debug)]
pub(crate) struct StatCache<T> {
    entries: BTreeMap<String, (PathBuf, FileStamp, T)>,
}

impl<T> Default for StatCache<T> {
    fn default() -> Self {
        Self { entries: BTreeMap::new() }
    }
}

impl<T: Clone> StatCache<T> {
    /// Check the cache for `key` at `path`. Returns `(hit, pre_read_stat)`.
    pub(crate) fn get_if_fresh(&self, key: &str, path: &Path) -> (Option<T>, Option<(FileStamp, bool)>) {
        let now = wall_now();
        let before = file_stat(path, now);
        if let Some((stamp, true)) = before {
            if let Some((cached_path, cached_stamp, val)) = self.entries.get(key) {
                if cached_path == path && *cached_stamp == stamp {
                    return (Some(val.clone()), before);
                }
            }
        }
        (None, before)
    }

    /// Store `val` for `key` only when `before` was settled and post-read stat still matches.
    pub(crate) fn store_if_settled(
        &mut self,
        key: &str,
        path: &Path,
        before: Option<(FileStamp, bool)>,
        val: T,
    ) {
        if let Some((stamp, true)) = before {
            let now = wall_now();
            if let Some((after_stamp, true)) = file_stat(path, now) {
                if after_stamp == stamp {
                    self.entries.insert(key.to_owned(), (path.to_path_buf(), stamp, val));
                    return;
                }
            }
        }
        self.entries.remove(key);
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    pub(crate) fn retain_keys(&mut self, active: &BTreeSet<String>) {
        self.entries.retain(|k, _| active.contains(k));
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Stat-cached read of a registered seat record (`Register::get_map`). Falls through to `get_map` on
/// absent own-file (preserving legacy import) or any stat/parse error (preserving fail-closed Err).
pub(crate) fn cached_seat_record(
    cache: &mut StatCache<Arc<Map<String, Value>>>,
    register: &crate::record::Register,
    seat: &str,
) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
    if !crate::record::valid_name(seat) {
        return Ok(None);
    }
    let path = register.own_path(seat);
    let (hit, before) = cache.get_if_fresh(seat, &path);
    if let Some(doc) = hit {
        return Ok(Some(doc));
    }
    match register.get_map(seat)? {
        Some(map) => {
            let arc = Arc::new(map);
            cache.store_if_settled(seat, &path, before, Arc::clone(&arc));
            Ok(Some(arc))
        }
        None => {
            cache.remove(seat);
            Ok(None)
        }
    }
}

/// Stat-cached read of a consumer state record (`crate::bodies::read_record`), never caching errors
/// or non-regular files.
pub(crate) fn cached_state_record(
    cache: &mut StatCache<Value>,
    key: &str,
    path: &Path,
) -> Result<Option<Value>, String> {
    let (hit, before) = cache.get_if_fresh(key, path);
    if let Some(doc) = hit {
        return Ok(Some(doc));
    }
    match crate::bodies::read_record(path) {
        Ok(Some(doc)) => {
            cache.store_if_settled(key, path, before, doc.clone());
            Ok(Some(doc))
        }
        Ok(None) => {
            cache.remove(key);
            Ok(None)
        }
        Err(e) => {
            cache.remove(key);
            Err(e)
        }
    }
}

/// Gen3 `fleetd/bones/live.py:aside(seat)`: why `seat` is set aside (a standing archive record),
/// or `None` when no record exists, the record ended, or the record will not read.
pub fn aside_for_seat(global_dir: &Path, seat: &str) -> Option<String> {
    match archive_live(global_dir, seat) {
        Ok((Some(rec), None)) => Some(archive_phrase(&rec)),
        Ok(_) | Err(_) => None,
    }
}

fn sanitize_session_key(session: &str) -> String {
    session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(80)
        .collect()
}

fn read_counters_json(global_dir: &Path, session: &str) -> Result<Option<Map<String, Value>>, String> {
    let key = sanitize_session_key(session);
    let path = global_dir
        .join(".state")
        .join("reflex-state")
        .join(key)
        .join("counters.json");
    let file = match open_no_follow(&path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("counters unreadable: {e}")),
    };
    let meta = file.metadata().map_err(|e| format!("counters stat: {e}"))?;
    if !meta.is_file() {
        return Err("counters is not a regular file".to_string());
    }
    let mut raw = Vec::new();
    file.take(MAX_COUNTERS_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("counters read: {e}"))?;
    if raw.len() as u64 > MAX_COUNTERS_BYTES {
        return Err("counters exceeds read limit".to_string());
    }
    match fleetd_infra::json::decode::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err("counters is not a JSON object".to_string()),
        Err(e) => Err(format!("counters JSON error: {e}")),
    }
}

fn edge_epoch(v: Option<&Value>, now: f64) -> Option<f64> {
    let n = v.and_then(Value::as_f64)?;
    (n.is_finite() && n <= now + 60.0).then_some(n)
}

/// Pure decision logic for `recorded_failure` over an already-read `counters.json` object.
fn recorded_failure_from_counters(counters: &Map<String, Value>, now: f64) -> Option<Value> {
    let err = counters
        .get("turn-ended-error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut call = edge_epoch(counters.get("call-at"), now);
    let opened = edge_epoch(counters.get("turn-opened-at"), now);
    let ended = edge_epoch(counters.get("turn-ended-at"), now)?;
    if counters.get("call-edges").and_then(Value::as_i64) != Some(CALL_EDGES)
        && call.is_some_and(|c| c > ended)
        && opened.is_none_or(|o| o <= ended)
    {
        call = None;
    }
    if call.is_some_and(|c| c > ended) || opened.is_some_and(|o| o > ended) {
        return None;
    }
    let uuid = counters
        .get("turn-ended-prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{ended}"));
    let text: String = counters
        .get("turn-ended-text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(err)
        .chars()
        .take(160)
        .collect();
    Some(json!({
        "uuid": uuid,
        "at": ended,
        "error": err,
        "text": text,
    }))
}

/// Gen3 `fleetd/seats/state.py:_recorded_failure`: returns `{uuid, at, error, text}` when the
/// seat's hook record's newest edge is a StopFailure API-error turn end and nothing ran since.
pub fn recorded_failure(global_dir: &Path, session: &str, now: f64) -> Option<Value> {
    if session.trim().is_empty() {
        return None;
    }
    let counters = match read_counters_json(global_dir, session) {
        Ok(Some(c)) => c,
        Ok(None) | Err(_) => return None,
    };
    recorded_failure_from_counters(&counters, now)
}

/// Live composed api reading (`ledger_reading` + `turn_reading`) with `aside` already resolved by the
/// caller (avoids re-reading `<global>/.state/seat-archive/<seat>.json` after `seat_hold` proved no archive).
#[allow(clippy::too_many_arguments)]
pub(crate) fn seat_api_reading_with_aside(
    seat: &str,
    now: f64,
    ledger: LedgerInput<'_>,
    ended: Option<&Value>,
    rested: Option<&str>,
    aside: Option<&str>,
    proxy_hold: Option<(Option<f64>, Option<String>)>,
    hold_unread: Option<String>,
) -> ApiReading {
    let settings = ledger.settings;
    let got = ledger_reading(seat, now, ledger);
    turn_reading(
        now,
        got,
        ended,
        rested,
        aside,
        proxy_hold,
        settings,
        hold_unread,
    )
}

/// Live composed api reading (`ledger_reading` + `turn_reading`) with `aside` bound to
/// `<global>/.state/seat-archive/<seat>.json` via `aside_for_seat`.
#[allow(clippy::too_many_arguments)]
pub fn seat_api_reading(
    global_dir: &Path,
    seat: &str,
    now: f64,
    ledger: LedgerInput<'_>,
    ended: Option<&Value>,
    rested: Option<&str>,
    proxy_hold: Option<(Option<f64>, Option<String>)>,
    hold_unread: Option<String>,
) -> ApiReading {
    let aside = aside_for_seat(global_dir, seat);
    seat_api_reading_with_aside(
        seat,
        now,
        ledger,
        ended,
        rested,
        aside.as_deref(),
        proxy_hold,
        hold_unread,
    )
}

/// The proxy-usage ledger the api sensor folds, beneath the fleet global dir (gen3 `proxyusage.LEDGER`).
pub const LEDGER: &str = "proxy-usage.jsonl";
/// The seat-health fold's checkpoint name under `.state/capacity-board/` (ledger_resume's one checkpoint folder).
pub const CHECKPOINT: &str = "seat-health-api-fold";

/// Fold one ledger line into the api rows (a line that is not JSON is no row).
pub fn fold_line(state: &mut ApiState, line: &str) {
    if let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
        state.add(&row);
    }
}

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

/// The api rows as a checkpoint (gen3 `_Api.to_data`/`from_data`). The rows are held by epoch, never by byte offset, so a
/// receipted head trim needs no rebase of its own: the window prune drops whatever aged out. The kind is the one the
/// proxy-dead wall's checkpoint was first written under, so its kept checkpoint still loads.
impl Checkpoint for ApiState {
    const KIND: &'static str = "proxy-api-fold";

    fn save(&self) -> Value {
        let seats: Map<String, Value> = self.seats.iter().map(|(seat, rows)| {
            let rows = rows.iter().map(|r| json!([bits_json(r.at), r.failed, r.sign, r.size, r.session, r.held])).collect();
            (seat.clone(), Value::Array(rows))
        }).collect();
        let retry: Map<String, Value> = self.retry.iter().map(|(k, v)| (k.clone(), bits_json(*v))).collect();
        let retry_s: Map<String, Value> = self.retry_s.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let provider: Map<String, Value> = self.provider.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let said: Map<String, Value> = self.said.iter().map(|(k, (at, w))| (k.clone(), json!([bits_json(*at), w]))).collect();
        json!({"window_s": bits_json(self.window_s), "newest": bits_json(self.newest), "seats": seats, "retry": retry,
               "retry_s": retry_s, "provider": provider, "said": said})
    }

    fn load(doc: &Value) -> Option<Self> {
        let o = doc.as_object()?;
        let mut state = ApiState::new(bits_of(o.get("window_s")?)?);
        state.newest = bits_of(o.get("newest")?)?;
        for (seat, rows) in o.get("seats")?.as_object()? {
            let mut kept = Vec::new();
            for item in rows.as_array()? {
                let a = item.as_array()?;
                kept.push(ApiRow {
                    at: bits_of(a.first()?)?,
                    failed: a.get(1)?.as_bool()?,
                    sign: opt_str(a.get(2)),
                    size: a.get(3)?.as_i64(),
                    session: opt_str(a.get(4)),
                    held: a.get(5)?.as_bool()?,
                });
            }
            state.seats.insert(seat.clone(), kept);
        }
        for (k, v) in o.get("retry")?.as_object()? {
            state.retry.insert(k.clone(), bits_of(v)?);
        }
        for (k, v) in o.get("retry_s")?.as_object()? {
            state.retry_s.insert(k.clone(), v.as_i64()?);
        }
        for (k, v) in o.get("provider")?.as_object()? {
            state.provider.insert(k.clone(), v.as_str()?.to_owned());
        }
        // A checkpoint kept before the provider's words were held has none: an empty map, never an unread fold.
        for (k, v) in o.get("said").and_then(Value::as_object).into_iter().flatten() {
            if let Some([at, w]) = v.as_array().map(Vec::as_slice) {
                if let (Some(at), Some(w)) = (bits_of(at), w.as_str()) { state.said.insert(k.clone(), (at, w.to_owned())); }
            }
        }
        Some(state)
    }

    fn rebase(&mut self, _dropped: u64) -> bool {
        true
    }
}

/// The api sensor's fold over the proxy-usage ledger (gen3 `seathealthread._Api` behind `Reader._ledger_reading`), resumed
/// across ticks and restarts from its checkpoint.
#[derive(Debug)]
pub struct ApiFold {
    path: PathBuf,
    ckpt: PathBuf,
    window_s: f64,
    save_every_s: f64,
    /// The cursor and the retained rows; None until the first read (the checkpoint's, else a cold fold at the window).
    slot: Option<(LedgerCursor, ApiState)>,
    loaded: bool,
    /// When the checkpoint was last written, and the cursor it holds.
    saved: Option<(f64, LedgerCursor)>,
    empty: ApiState,
    /// Why the last read did not read the ledger, or None: an unread ledger reads every seat's api sensor UNKNOWN.
    pub why: Option<String>,
}

impl ApiFold {
    /// A fold over `<global>/proxy-usage.jsonl` keeping `window_s` of rows, its checkpoint written at most every
    /// `save_every_s` (`bones.seathealth.checkpoint_every_s`; 0 writes it at every read that moved).
    pub fn new(global: &Path, window_s: f64, save_every_s: f64) -> ApiFold {
        let path = global.join(LEDGER);
        let ckpt = checkpoint_path(&path, CHECKPOINT);
        ApiFold { path, ckpt, window_s, save_every_s, slot: None, loaded: false, saved: None, empty: ApiState::new(window_s), why: None }
    }

    /// The retained request rows per seat over the window.
    pub fn state(&self) -> &ApiState {
        self.slot.as_ref().map_or(&self.empty, |(_, s)| s)
    }

    /// Fold what the ledger gained since the last read (or since the checkpoint, on the first read after a start), drop
    /// rows past the window, and save the checkpoint when it is due. An absent ledger is no fault and holds what was read.
    pub fn read(&mut self, now: f64) {
        let floor = now - self.window_s;
        if !self.loaded {
            self.loaded = true;
            self.slot = ledger_resume::load::<ApiState>(&self.ckpt).map(|(c, mut s)| {
                s.window_s = self.window_s;
                (c, s)
            });
        }
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.why = None;
                if let Some((_, s)) = self.slot.as_mut() {
                    s.prune(floor);
                }
                return;
            }
            _ => {}
        }
        let window_s = self.window_s;
        match ledger_resume::fold_resumed(&self.path, &mut self.slot, Some(floor), || ApiState::new(window_s), |s, _, line| fold_line(s, line)) {
            Ok(_) => self.why = None,
            Err(e) => {
                self.why = Some(format!("the proxy-usage ledger {} did not read: {e}", self.path.display()));
                return;
            }
        }
        let Some((cursor, state)) = self.slot.as_mut() else { return };
        state.prune(floor);
        let due = self.saved.is_none_or(|(at, c)| c != *cursor && now - at >= self.save_every_s);
        if due {
            ledger_resume::save(&self.ckpt, cursor, &*state);
            self.saved = Some((now, *cursor));
        }
    }
}

/// gen3 `fleetd/seats/state.py` `Seats._hold`: why `seat` is held on purpose (rested, set aside, wanted down, walled,
/// frozen), or None; `Err` names a hold record that did not read, which the Tick reads as no hold (gen3 `Reader.rested`:
/// "a hold that will not read is no hold"). Not ported: gen3's last arm, a coordinator whose reader exited.
pub fn seat_hold(global: &Path, seat: &str, record: &Map<String, Value>, freeze_dir: &str, now: f64) -> Result<Option<String>, String> {
    use crate::wake::{read::rest_record, rest, Reader};
    match rest_record(global, seat) {
        Reader::Unknown(why) => return Err(format!("its rest record does not read: {why}")),
        Reader::Read(r) if !rest::over(&r, now) => return Ok(Some(format!("it is {}", rest::phrase(&r)))),
        _ => {}
    }
    match archive_live(global, seat) {
        Ok((Some(rec), None)) => return Ok(Some(format!("it is {}", archive_phrase(&rec)))),
        Ok((None, None)) => {}
        Ok((_, Some(_))) | Err(_) => return Err("its archive record does not read".to_owned()),
    }
    if let Some(down) = rest::down_of(record) {
        return Ok(Some(format!("it is wanted down: {}", rest::describe_down(&down))));
    }
    if record.contains_key(crate::lifecycle::PARK_FIELD) {
        let doc = Value::Object(record.clone());
        if let Some(why) = crate::lifecycle::admission_reason(&doc)? {
            return Ok(Some(format!("it is walled: {why}")));
        }
    }
    match crate::lifecycle::read_freeze(global, freeze_dir, seat) {
        (_, Some(why)) => Err(format!("its freeze record does not read: {why}")),
        (Some(f), None) if !f.until.is_some_and(|u| u <= now) => Ok(Some(format!(
            "it is frozen: a freeze record stands, until {} (actor not recorded)",
            f.until.map_or_else(|| "thawed".to_owned(), crate::wake::rest::epoch_ts)
        ))),
        _ => Ok(None),
    }
}

/// gen3 `foldresume.read_transition(global, seat, session)` as `Reader.receipt` reads it: the placement receipt the fold
/// wrote for `session` (`<global>/.state/fold-transitions/<session>.json`) and its mtime, as the receipt the fold sensor
/// and its page carry. `Ok(None)`: no receipt, no fold to watch. `Err`: one that does not read or bind this seat.
pub fn fold_receipt(global: &Path, seat: &str, session: &str) -> Result<Option<(FoldReceipt, Value)>, String> {
    if session.is_empty() || session.contains('/') {
        return Err("the fold session ID does not bind".to_owned());
    }
    let path = global.join(".state").join("fold-transitions").join(format!("{session}.json"));
    let file = match open_no_follow(&path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("no readable way back for the live fold".to_owned()),
    };
    let meta = file.metadata().map_err(|_| "no readable way back for the live fold".to_owned())?;
    let mut raw = Vec::new();
    if !meta.is_file() || file.take(MAX_COUNTERS_BYTES + 1).read_to_end(&mut raw).is_err() || raw.len() as u64 > MAX_COUNTERS_BYTES {
        return Err("no readable way back for the live fold".to_owned());
    }
    let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(&raw) else {
        return Err("the way back is not a receipt".to_owned());
    };
    let text = |k: &str| row.get(k).and_then(Value::as_str);
    let previous = text("previous").filter(|p| !p.trim().is_empty() && *p != session);
    let shaped = previous.is_some_and(|p| row.get("port").is_some_and(|v| !v.is_null()) || crate::sessions::is_valid_session_id(p));
    if row.get("v").and_then(Value::as_i64) != Some(1) || text("seat") != Some(seat) || text("fold") != Some(session) || !shaped {
        return Err("the way back does not bind this seat and fold session".to_owned());
    }
    let at = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let harness_size = row.get("harness_size").and_then(Value::as_i64);
    let doc = json!({"source": "transition", "status": "placed", "at": at, "new_session": session,
        "config_home": row.get("config_home"), "project": row.get("project"), "harness_size": harness_size});
    Ok(Some((FoldReceipt { at, new_session: session.to_owned(), harness_size }, doc)))
}

/// gen3 `fleetd/bones/live.py` `live_fold(seat, receipt)`: the seat is confirmed on the placed fold. Its record names the
/// fold's session, the census (whole) finds its one own window on this host, that window's harness filed the fold's
/// session itself, unshared, from the receipt's config home, and the session's transcript is in the receipt's project.
/// A transcript with a linked copy is not proved here (gen3 proves it by the window's cwd) and reads not confirmed.
pub fn live_fold(record: &Map<String, Value>, receipt: &Value, census: &crate::census::Census, seat: &str) -> bool {
    let doc = Value::Object(record.clone());
    let want = receipt.get("new_session").and_then(Value::as_str);
    if record.get("error").is_some_and(|e| !e.is_null()) || crate::census::remote_node(&doc).is_some()
        || record.get("session").and_then(Value::as_str) != want || !census.complete() {
        return false;
    }
    let Some(row) = own_row(record, census, seat) else { return false };
    let (Some(home), Some(_cwd)) = (row.home.as_deref(), row.cwd.as_deref()) else { return false };
    let real = |p: &str| std::fs::canonicalize(p).ok();
    if row.session.as_deref() != want || row.session_via != Some("harness") || row.session_shared
        || real(home).map(|h| h.to_string_lossy().into_owned()).as_deref() != receipt.get("config_home").and_then(Value::as_str) {
        return false;
    }
    let Some(store) = real(&format!("{home}/projects")) else { return false };
    let name = format!("{}.jsonl", want.unwrap_or_default());
    let copies: Vec<PathBuf> = std::fs::read_dir(&store).into_iter().flatten().flatten().map(|d| d.path().join(&name)).filter(|p| p.symlink_metadata().is_ok()).collect();
    if copies.len() != 1 || copies[0].symlink_metadata().map_or(true, |m| !m.is_file()) {
        return false;
    }
    copies[0].parent().map(|p| p.to_string_lossy().into_owned()).as_deref() == receipt.get("project").and_then(Value::as_str)
}

/// The census row of the seat's one own window (gen3 `proctree.own_window`), or None when it has none or several.
pub fn own_row<'c>(record: &Map<String, Value>, census: &'c crate::census::Census, seat: &str) -> Option<&'c crate::census::Row> {
    let pids = census.by_seat.get(seat)?;
    if pids.is_empty() {
        return None;
    }
    let rec: crate::SeatRecord = serde_json::from_value(Value::Object(record.clone())).ok()?;
    let rows: Vec<crate::lifecycle::ProcessRow> = census.rows.iter().filter(|r| pids.contains(&r.pid)).map(|r| crate::lifecycle::ProcessRow {
        pid: i64::from(r.pid), session: r.session.clone(), pane: r.pane.clone(), child: r.child, headless: r.headless, cli: r.cli,
        seat: r.seat.clone(), home: r.home.clone(), comm: Some(r.comm.clone()),
    }).collect();
    match crate::lifecycle::own_window(&rec, &rows).ok()?.as_slice() {
        [pid] => census.rows.iter().find(|r| i64::from(r.pid) == *pid),
        _ => None,
    }
}

/// The most of a pane's screen a hang page carries (its last characters: the newest lines).
pub const SCREEN_CHARS: usize = 3000;
/// The kernel's clock ticks a second, the unit of /proc's utime and stime (USER_HZ, 100 on every Linux ABI fleet runs).
const CLK_TCK: f64 = 100.0;

/// gen3 `seathealthread.main_thread(proc, pid)`: (tid, comm) of a CLI's main thread, the one thread named `main` or
/// `*-main` (a Devin CLI's interface thread is `devin-main`), else the pid's own.
pub fn main_thread(proc: &Path, pid: i64) -> (i64, Option<String>) {
    let task = proc.join(pid.to_string()).join("task");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&task).into_iter().flatten().flatten() {
        let tid = entry.file_name().to_string_lossy().into_owned();
        // fail-open-allow: a thread whose comm does not read is not named main; the pid's own thread is read instead.
        let Ok(comm) = std::fs::read(entry.path().join("comm")) else { continue };
        let comm = String::from_utf8_lossy(&comm).trim().to_owned();
        if let (Ok(tid), true) = (tid.parse::<i64>(), comm == "main" || comm.ends_with("-main")) {
            found.push((tid, comm));
        }
    }
    match found.as_slice() {
        [(tid, comm)] => (*tid, Some(comm.clone())),
        _ => (pid, None),
    }
}

/// gen3 `seathealthread.thread_sample(proc, pid, tid)`: (utime+stime clock ticks, voluntary context switches) of one
/// thread, or None when either file does not read.
pub fn thread_sample(proc: &Path, pid: i64, tid: i64) -> Option<(u64, u64)> {
    let base = proc.join(pid.to_string()).join("task").join(tid.to_string());
    // fail-open-allow: an unread /proc file is None, which reads the hang sensor UNREAD, never a sample.
    let stat = std::fs::read(base.join("stat")).ok()?;
    // fail-open-allow: as above, an unread status is no sample.
    let status = std::fs::read_to_string(base.join("status")).ok()?;
    let close = stat.iter().rposition(|b| *b == b')')?;
    let rest = String::from_utf8_lossy(stat.get(close + 2..)?);
    let mut f = rest.split_whitespace();
    let ticks = f.nth(11)?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?;
    let vol = status.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?.trim().parse().ok()?;
    Some((ticks, vol))
}

/// The hang sensor's settings (`seats.hang_*`, gen3 209688a8).
#[derive(Debug, Clone)]
pub struct HangSettings {
    pub enabled: bool,
    pub cpu_share: f64,
    pub min_sleeps_per_s: f64,
    pub confirm_s: f64,
}

/// One hang reading, gen3's `(firing, reading, why, since, screen)`: `firing` None is unread.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HangRecord {
    pub firing: Option<bool>,
    pub reading: Option<String>,
    pub why: Option<String>,
    pub since: Option<f64>,
    pub screen: Option<String>,
}

#[derive(Debug, Clone)]
struct HangPrior {
    ident: (i64, u64, i64),
    at: f64,
    ticks: u64,
    vol: u64,
    got: HangRecord,
}

/// The hang sensor's held state (gen3 `Reader._hang` and `_main_tid`): each seat's last main-thread sample and the
/// verdict it gave, and each CLI incarnation's main thread, resolved once.
#[derive(Debug, Default)]
pub struct HangWatch {
    seats: BTreeMap<String, HangPrior>,
    main_tid: BTreeMap<(i64, u64), (i64, Option<String>)>,
}

impl HangWatch {
    /// Drop a seat's held sample (a hold, an unread CLI): its next read is a new baseline.
    pub fn forget(&mut self, seat: &str) {
        self.seats.remove(seat);
    }

    /// gen3 `Reader.hang_reading(seat, now)`. `cli` is the seat's live CLI window `(pid, starttime)` or why there is
    /// none (None: no CLI binding here); `screen` reads the pane's screen once, when an episode opens.
    pub fn reading(&mut self, seat: &str, now: f64, s: &HangSettings, proc: &Path, cli: Option<Result<(i64, u64), String>>, screen: &mut dyn FnMut() -> String) -> HangRecord {
        let unread = |why: String| HangRecord { why: Some(why), ..HangRecord::default() };
        if !s.enabled {
            self.forget(seat);
            return unread("seats.hang_detect.enabled is off".to_owned());
        }
        let (pid, birth) = match cli {
            None => return unread("no CLI process binding here".to_owned()),
            Some(Err(why)) => {
                self.forget(seat);
                return unread(why);
            }
            Some(Ok(ident)) => ident,
        };
        if self.main_tid.len() > 512 {
            self.main_tid.clear();
        }
        let (tid, comm) = self.main_tid.entry((pid, birth)).or_insert_with(|| main_thread(proc, pid)).clone();
        let Some((ticks, vol)) = thread_sample(proc, pid, tid) else {
            self.forget(seat);
            self.main_tid.remove(&(pid, birth));
            return unread(format!("its CLI's main thread (pid {pid} tid {tid}) did not read"));
        };
        let name = format!("pid {pid} tid {tid}{}", comm.map(|c| format!(" {c}")).unwrap_or_default());
        let ident = (pid, birth, tid);
        let prior = match self.seats.get(seat) {
            Some(p) if p.ident == ident => p.clone(),
            _ => {
                let got = HangRecord { firing: Some(false), ..HangRecord::default() };
                self.seats.insert(seat.to_owned(), HangPrior { ident, at: now, ticks, vol, got: got.clone() });
                let reading = format!("first read of its CLI's main thread ({name}); the confirming read is due in {}s", s.confirm_s as i64);
                return HangRecord { reading: Some(reading), ..got };
            }
        };
        let elapsed = now - prior.at;
        if elapsed < s.confirm_s {
            let mut got = prior.got;
            got.reading = got.reading.or_else(|| Some(format!("its CLI's main thread ({name}) is read again at the confirm window")));
            return got;
        }
        let share = ticks.saturating_sub(prior.ticks) as f64 / CLK_TCK / elapsed;
        let sleeps = vol.saturating_sub(prior.vol) as f64 / elapsed;
        let hot = share > s.cpu_share && sleeps < s.min_sleeps_per_s;
        let mut reading = format!("its CLI's main thread ({name}) ran {}% of a core with {sleeps:.2} voluntary sleeps/s over {}s", (share * 100.0).round() as i64, elapsed.round() as i64);
        let was = prior.got.firing == Some(true);
        let (since, shot) = if hot {
            reading = format!("HUNG: {reading} (a loop that never blocks)");
            if was { (prior.got.since, prior.got.screen) } else { (Some(prior.at), Some(screen())) }
        } else {
            (None, None)
        };
        let got = HangRecord { firing: Some(hot), reading: Some(reading), why: None, since, screen: shot };
        self.seats.insert(seat.to_owned(), HangPrior { ident, at: now, ticks, vol, got: got.clone() });
        got
    }
}

/// Each live thread of a process and its own `write_bytes` (`/proc/<pid>/task/<tid>/io`): the bytes it caused to be sent to
/// the storage layer, real disk. `wchar` would also count pipes, sockets and tmpfs, so a chatty CLI would read as a disk
/// writer it is not. The process's own file, `/proc/<pid>/io`, is not read: the kernel adds to it the lifetime total of every
/// child the process reaps, so a tool that wrote 3.7 GB and ended read as a 12 MB/s burst of the CLI (12-15 06:02Z, two
/// seats paged). None when the live thread set or any live counter cannot be read.
pub fn thread_writes(proc: &Path, pid: i64) -> Option<BTreeMap<u64, u64>> {
    // fail-open-allow: an unread task folder is None, which reads the write sensor UNREAD, never a zero rate.
    let tasks = std::fs::read_dir(proc.join(pid.to_string()).join("task")).ok()?;
    let mut got = BTreeMap::new();
    for entry in tasks {
        let t = entry.ok()?;
        let tid = t.file_name().to_str()?.parse().ok()?;
        // Only a vanished thread can be omitted, whatever its read answered (one that ends between the open and the read
        // answers ESRCH). Dropping a live thread on a failed read would count zero now and its entire lifetime when its
        // counter next reads.
        // fail-open-allow: a failed read of a live thread makes the whole look None, so the sensor reads UNREAD.
        let raw = match std::fs::read_to_string(t.path().join("io")) {
            Ok(raw) => raw,
            Err(_) if matches!(t.path().try_exists(), Ok(false)) => continue,
            Err(_) => return None,
        };
        let bytes = raw.lines().find_map(|l| l.strip_prefix("write_bytes:"))?.trim().parse().ok()?;
        got.insert(tid, bytes);
    }
    (!got.is_empty()).then_some(got)
}

/// What the threads of one process wrote between two reads: a thread in both by its growth, a thread new since (or a reused
/// id, whose count went down) by all it shows. What a thread wrote after the first read and before it ended is not seen.
fn written(before: &BTreeMap<u64, u64>, now: &BTreeMap<u64, u64>) -> u64 {
    now.iter().map(|(tid, b)| b.checked_sub(before.get(tid).copied().unwrap_or(0)).unwrap_or(*b)).sum()
}

/// One write reading: `firing` None is unread; `mbps` the rate between two looks of one CLI process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WriteRecord {
    pub firing: Option<bool>,
    pub reading: Option<String>,
    pub why: Option<String>,
    pub since: Option<f64>,
    pub mbps: Option<f64>,
}

#[derive(Debug, Clone)]
struct WritePrior {
    ident: (i64, u64),
    at: f64,
    threads: BTreeMap<u64, u64>,
    /// The start of the first look of this run over the bar.
    since: Option<f64>,
}

/// The write sensor's held state: each seat's last [`thread_writes`] of its CLI process (pid and starttime) and when it was
/// read. 12-14 (meta f3fa1df3): Neon's agy wrote about 22.9 MB/s to disk (write_bytes 58.4 to 58.9 GB in 20 s) and no
/// board showed a seat's write rate; residents had one (`resident write rate`, fleetd-bones stack_pass/watch.rs), seats
/// none. It reads the threads of the seat's own CLI process only: a child it spawns (a tool, a language server) is not
/// counted, running or ended.
#[derive(Debug, Default)]
pub struct WriteWatch {
    seats: BTreeMap<String, WritePrior>,
}

impl WriteWatch {
    /// Drop a seat's held counter (a hold, an unread CLI): its next read is a new baseline.
    pub fn forget(&mut self, seat: &str) {
        self.seats.remove(seat);
    }

    /// The seat's disk write rate between this look and its last, firing at or over `max_mbps` (`seats.write_mbps_max`;
    /// 0 turns the sensor off) on two looks in a row: a burst that ended inside one look is named in the reading and pages
    /// nobody, since what it would ask for (interrupt the write) has nothing left to act on. `cli` is the seat's live CLI window `(pid, starttime)` or why there is none. A first look,
    /// or a new process, is a baseline: firing false, no rate yet.
    pub fn reading(&mut self, seat: &str, now: f64, max_mbps: f64, proc: &Path, cli: Option<Result<(i64, u64), String>>) -> WriteRecord {
        let unread = |why: String| WriteRecord { why: Some(why), ..WriteRecord::default() };
        if max_mbps.is_nan() || max_mbps <= 0.0 {
            self.forget(seat);
            return unread("seats.write_mbps_max is 0: the write sensor is off".to_owned());
        }
        let ident = match cli {
            None => return unread("no CLI process binding here".to_owned()),
            Some(Err(why)) => {
                self.forget(seat);
                return unread(why);
            }
            Some(Ok(ident)) => ident,
        };
        let pid = ident.0;
        let Some(threads) = thread_writes(proc, pid) else {
            self.forget(seat);
            return unread(format!("its CLI's io counters (pid {pid}) did not read"));
        };
        let prior = match self.seats.get(seat) {
            Some(p) if p.ident == ident && now > p.at => p.clone(),
            _ => {
                self.seats.insert(seat.to_owned(), WritePrior { ident, at: now, threads, since: None });
                let reading = format!("first read of its CLI's disk writes (pid {pid}); the rate is read at the next look");
                return WriteRecord { firing: Some(false), reading: Some(reading), ..WriteRecord::default() };
            }
        };
        let elapsed = now - prior.at;
        let mbps = written(&prior.threads, &threads) as f64 / elapsed / 1e6;
        let over = mbps >= max_mbps;
        let firing = over && prior.since.is_some();
        let since = if over { prior.since.or(Some(prior.at)) } else { None };
        let reading = format!("{}its CLI (pid {pid}) wrote {mbps:.1} MB/s to disk over {}s (write_bytes of its own threads; seats.write_mbps_max {max_mbps}){}",
            if firing { "WRITING: " } else { "" }, elapsed.round() as i64, if over && !firing { "; read again at the next look before it pages" } else { "" });
        self.seats.insert(seat.to_owned(), WritePrior { ident, at: now, threads, since });
        WriteRecord { firing: Some(firing), reading: Some(reading), why: None, since: since.filter(|_| firing), mbps: Some(mbps) }
    }
}

impl ApiFold {
    /// The fold's retained request rows (every seat's rows over its window) for the heap census.
    pub fn census(&self) -> fleetd_infra::heap::Reading {
        let state = self.state();
        let rows: usize = state.seats.values().map(Vec::len).sum();
        fleetd_infra::heap::Reading::new("seats.health.api_fold", "health_read.rs:ApiFold::slot", "bones.seathealth.api_window_s of proxy-usage rows")
            .of(rows, state)
    }
}

/// Instance-owned stat-keyed cache for `healthtick::Tick`'s per-seat JSON state files (seat records,
/// rest records, archive records, reflex-state counters, fold-transition receipts). Strictly pruned
/// to the active seat/session set at the end of every pass.
#[derive(Debug, Default)]
pub(crate) struct HealthReadCache {
    seats: StatCache<Arc<Map<String, Value>>>,
    rests: StatCache<crate::wake::rest::RestRecord>,
    archives: StatCache<Option<String>>,
    counters: StatCache<Arc<Map<String, Value>>>,
    folds: StatCache<(FoldReceipt, Value)>,
}

impl HealthReadCache {
    pub(crate) fn seat_record(
        &mut self,
        register: &crate::record::Register,
        seat: &str,
    ) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        cached_seat_record(&mut self.seats, register, seat)
    }

    /// Cached equivalent of `seat_hold`, using a pre-resolved `rest_dir` so `settings.json` is not
    /// re-read per seat, and stat-caching settled rest & archive records. Returns `(hold_result,
    /// archive_known_absent)` so the api sensor can skip a duplicate archive lookup when `seat_hold`
    /// already proved no live archive stands.
    pub(crate) fn seat_hold_cached(
        &mut self,
        global: &Path,
        rest_dir: &Path,
        seat: &str,
        record: &Map<String, Value>,
        freeze_dir: &str,
        now: f64,
    ) -> (Result<Option<String>, String>, bool) {
        use crate::wake::{read::rest_record_in, rest, Reader};

        let rest_path = crate::lifecycle::rest_path_in(rest_dir, seat);
        let (rest_hit, rest_before) = self.rests.get_if_fresh(seat, &rest_path);
        if let Some(r) = rest_hit {
            if !rest::over(&r, now) {
                return (Ok(Some(format!("it is {}", rest::phrase(&r)))), false);
            }
        } else {
            match std::fs::symlink_metadata(&rest_path) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.rests.remove(seat);
                }
                _ => match rest_record_in(rest_dir, seat) {
                    Reader::Unknown(why) => {
                        self.rests.remove(seat);
                        return (Err(format!("its rest record does not read: {why}")), false);
                    }
                    Reader::Read(r) => {
                        let active = !rest::over(&r, now);
                        let phrase = active.then(|| format!("it is {}", rest::phrase(&r)));
                        self.rests.store_if_settled(seat, &rest_path, rest_before, r);
                        if let Some(msg) = phrase {
                            return (Ok(Some(msg)), false);
                        }
                    }
                    Reader::Absent => {
                        self.rests.remove(seat);
                    }
                },
            }
        }

        let arch_path = crate::record::archive_path(global, seat);
        let (arch_hit, arch_before) = self.archives.get_if_fresh(seat, &arch_path);
        if let Some(cached_phrase) = arch_hit {
            if let Some(phrase) = cached_phrase {
                return (Ok(Some(format!("it is {phrase}"))), false);
            }
        } else {
            match std::fs::symlink_metadata(&arch_path) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.archives.remove(seat);
                }
                _ => match archive_live(global, seat) {
                    Ok((Some(rec), None)) => {
                        let phrase = archive_phrase(&rec);
                        self.archives.store_if_settled(seat, &arch_path, arch_before, Some(phrase.clone()));
                        return (Ok(Some(format!("it is {phrase}"))), false);
                    }
                    Ok((None, None)) => {
                        self.archives.store_if_settled(seat, &arch_path, arch_before, None);
                    }
                    Ok((_, Some(_))) | Err(_) => {
                        self.archives.remove(seat);
                        return (Err("its archive record does not read".to_owned()), false);
                    }
                },
            }
        }

        if let Some(down) = rest::down_of(record) {
            return (Ok(Some(format!("it is wanted down: {}", rest::describe_down(&down)))), true);
        }
        if record.contains_key(crate::lifecycle::PARK_FIELD) {
            let doc = Value::Object(record.clone());
            match crate::lifecycle::admission_reason(&doc) {
                Ok(Some(why)) => return (Ok(Some(format!("it is walled: {why}"))), true),
                Ok(None) => {}
                Err(e) => return (Err(e), true),
            }
        }
        let freeze_res = match crate::lifecycle::read_freeze(global, freeze_dir, seat) {
            (_, Some(why)) => Err(format!("its freeze record does not read: {why}")),
            (Some(f), None) if !f.until.is_some_and(|u| u <= now) => Ok(Some(format!(
                "it is frozen: a freeze record stands, until {} (actor not recorded)",
                f.until.map_or_else(|| "thawed".to_owned(), crate::wake::rest::epoch_ts)
            ))),
            _ => Ok(None),
        };
        (freeze_res, true)
    }

    pub(crate) fn recorded_failure_cached(&mut self, global: &Path, session: &str, now: f64) -> Option<Value> {
        if session.trim().is_empty() {
            return None;
        }
        let key = sanitize_session_key(session);
        let path = global.join(".state").join("reflex-state").join(&key).join("counters.json");
        let (hit, before) = self.counters.get_if_fresh(&key, &path);
        if let Some(counters) = hit {
            return recorded_failure_from_counters(&counters, now);
        }
        if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == ErrorKind::NotFound) {
            self.counters.remove(&key);
            return None;
        }
        match read_counters_json(global, session) {
            Ok(Some(map)) => {
                let arc = Arc::new(map);
                self.counters.store_if_settled(&key, &path, before, Arc::clone(&arc));
                recorded_failure_from_counters(&arc, now)
            }
            Ok(None) | Err(_) => {
                self.counters.remove(&key);
                None
            }
        }
    }

    pub(crate) fn fold_receipt_cached(&mut self, global: &Path, seat: &str, session: &str) -> Result<Option<(FoldReceipt, Value)>, String> {
        if session.is_empty() || session.contains('/') {
            return Err("the fold session ID does not bind".to_owned());
        }
        let cache_key = format!("{seat}\0{session}");
        let path = global.join(".state").join("fold-transitions").join(format!("{session}.json"));
        let (hit, before) = self.folds.get_if_fresh(&cache_key, &path);
        if let Some(got) = hit {
            return Ok(Some(got));
        }
        if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == ErrorKind::NotFound) {
            self.folds.remove(&cache_key);
            return Ok(None);
        }
        match fold_receipt(global, seat, session) {
            Ok(Some(got)) => {
                self.folds.store_if_settled(&cache_key, &path, before, got.clone());
                Ok(Some(got))
            }
            Ok(None) => {
                self.folds.remove(&cache_key);
                Ok(None)
            }
            Err(e) => {
                self.folds.remove(&cache_key);
                Err(e)
            }
        }
    }

    pub(crate) fn prune(
        &mut self,
        active_seats: &BTreeSet<String>,
        active_counter_keys: &BTreeSet<String>,
        active_fold_keys: &BTreeSet<String>,
    ) {
        self.seats.retain_keys(active_seats);
        self.rests.retain_keys(active_seats);
        self.archives.retain_keys(active_seats);
        self.counters.retain_keys(active_counter_keys);
        self.folds.retain_keys(active_fold_keys);
    }

    pub(crate) fn counter_key(session: &str) -> String {
        sanitize_session_key(session)
    }

    pub(crate) fn fold_key(seat: &str, session: &str) -> String {
        format!("{seat}\0{session}")
    }

    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, sampled, HeapSize};
        let total = self.seats.len() + self.rests.len() + self.archives.len() + self.counters.len() + self.folds.len();
        let seats_b = sampled(self.seats.entries.len(), self.seats.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + bytes_of(v.as_ref()) as usize
        });
        let counters_b = sampled(self.counters.entries.len(), self.counters.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + bytes_of(v.as_ref()) as usize
        });
        let archives_b = sampled(self.archives.entries.len(), self.archives.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + v.heap_bytes()
        });
        let rests_b = sampled(self.rests.entries.len(), self.rests.entries.iter(), |(k, (p, _, _))| {
            k.heap_bytes() + p.heap_bytes() + std::mem::size_of::<crate::wake::rest::RestRecord>()
        });
        let folds_b = sampled(self.folds.entries.len(), self.folds.entries.iter(), |(k, (p, _, (r, v)))| {
            k.heap_bytes() + p.heap_bytes() + r.new_session.heap_bytes() + bytes_of(v) as usize
        });
        let bytes = (seats_b + counters_b + archives_b + rests_b + folds_b) as u64;
        fleetd_infra::heap::Reading::new(
            "seats.health.read_cache",
            "health_read.rs:HealthReadCache",
            "stat-keyed seat/rest/archive/counters/fold records bounded by registered seats",
        )
        .entries(total)
        .bytes(bytes)
    }
}

/// Shared instance-owned stat-cache and per-pass census holder for seat clock passes
/// (`harnessver::Live`, `seatmem::Live`): avoids re-reading seat JSONs inside `Live::mains`,
/// avoids `vendor_comms()` re-reading all seat JSONs inside `walk_census()`, and stat-caches
/// the pass's own state record file.
#[derive(Default)]
pub(crate) struct SeatPassCache {
    seats: std::sync::Mutex<StatCache<Arc<Map<String, Value>>>>,
    state: std::sync::Mutex<StatCache<Value>>,
    pass_context: std::sync::Mutex<Option<(BTreeSet<String>, PathBuf)>>,
    direct_census: std::sync::Mutex<Option<crate::census::Census>>,
}

impl SeatPassCache {
    pub(crate) fn clear_census(&self) {
        *self.direct_census.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) {
        *self.pass_context.lock().unwrap_or_else(|e| e.into_inner()) = Some((vendored, state_root));
    }

    pub(crate) fn finish_pass(&self, active_seats: &BTreeSet<String>) {
        self.seats.lock().unwrap_or_else(|e| e.into_inner()).retain_keys(active_seats);
        *self.pass_context.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.direct_census.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn seat_record(
        &self,
        register: &crate::record::Register,
        seat: &str,
    ) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        let mut cache = self.seats.lock().unwrap_or_else(|e| e.into_inner());
        cached_seat_record(&mut cache, register, seat)
    }

    pub(crate) fn state_record(&self, key: &str, path: &Path) -> Result<Option<Value>, String> {
        let mut cache = self.state.lock().unwrap_or_else(|e| e.into_inner());
        cached_state_record(&mut cache, key, path)
    }

    pub(crate) fn with_census<T>(
        &self,
        duty: &crate::SeatsDuty,
        fallback: &crate::bodies::PassCensus,
        f: impl FnOnce(&crate::census::Census) -> T,
    ) -> T {
        if duty.proc_dir() == Path::new("/proc") {
            let ctx = self.pass_context.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((vendored, state_root)) = ctx {
                let mut g = self.direct_census.lock().unwrap_or_else(|e| e.into_inner());
                let c = g.get_or_insert_with(|| {
                    let options = crate::census::WalkOptions {
                        vendored,
                        state_dir: Some(state_root),
                        global_dir: Some(duty.fleet_global().to_path_buf()),
                        ..Default::default()
                    };
                    duty.walk_census_cached_with_options(&options)
                });
                return f(c);
            }
        }
        fallback.with(duty, f)
    }

    pub(crate) fn mains_over(
        &self,
        duty: &crate::SeatsDuty,
        fallback: &crate::bodies::PassCensus,
        seat: &str,
        record: &Map<String, Value>,
    ) -> Vec<i64> {
        let rows = self.with_census(duty, fallback, |c| {
            if c.rows.is_empty() {
                return Vec::new();
            }
            let by_seat_pids = if !c.by_seat.is_empty() {
                match c.by_seat.get(seat).filter(|p| !p.is_empty()) {
                    Some(pids) => Some(pids),
                    None => return Vec::new(),
                }
            } else {
                None
            };
            c.rows
                .iter()
                .filter(|r| match by_seat_pids {
                    Some(pids) => pids.contains(&r.pid),
                    None => r.seat.as_deref() == Some(seat),
                })
                .map(|r| crate::lifecycle::ProcessRow {
                    pid: i64::from(r.pid),
                    session: r.session.clone(),
                    pane: r.pane.clone(),
                    child: r.child,
                    headless: r.headless,
                    cli: r.cli,
                    seat: r.seat.clone(),
                    home: r.home.clone(),
                    comm: Some(r.comm.clone()),
                })
                .collect::<Vec<_>>()
        });
        if rows.is_empty() {
            return Vec::new();
        }
        let Ok(rec) = serde_json::from_value::<crate::SeatRecord>(Value::Object(record.clone())) else {
            return Vec::new();
        };
        crate::lifecycle::own_window(&rec, &rows).unwrap_or_default()
    }
}
