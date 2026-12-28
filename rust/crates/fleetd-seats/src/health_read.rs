
use fleetd_infra::filecache::FileStamp;
use crate::health::{ledger_reading, turn_reading, ApiReading, ApiRow, ApiSettings, ApiState, FoldReceipt, LedgerInput, MainBinding};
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
use fleetd_infra::time::now_epoch as wall_now;

/// Instance-owned, stat-keyed bounded file cache shared by seat-clock ticks (`seat-health`,
/// `seat-harness`, `seat-memory`). Entries are validated against their `FileStamp` plus its settle guard, never cache non-regular files, symlinks, or read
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
    /// Check the cache for `key` at `path` using a caller-supplied wall epoch `now`.
    /// Returns `(hit, pre_read_stat, missing_enoent)` from one `symlink_metadata` call.
    pub(crate) fn get_if_fresh_at(&self, key: &str, path: &Path, now: f64) -> (Option<T>, Option<(FileStamp, bool)>, bool) {
        let md = match std::fs::symlink_metadata(path) {
            Ok(md) => md,
            Err(e) if e.kind() == ErrorKind::NotFound => return (None, None, true),
            Err(_) => return (None, None, false),
        };
        if !md.file_type().is_file() {
            return (None, None, false);
        }
        let stamp = FileStamp::from_meta(&md);
        let settled = stamp.settled_at(now);
        if settled {
            if let Some((cached_path, cached_stamp, val)) = self.entries.get(key) {
                if cached_path == path && *cached_stamp == stamp {
                    return (Some(val.clone()), Some((stamp, true)), false);
                }
            }
        }
        (None, Some((stamp, settled)), false)
    }

    /// Check the cache for `key` at `path`. Returns `(hit, pre_read_stat)`.
    pub(crate) fn get_if_fresh(&self, key: &str, path: &Path) -> (Option<T>, Option<(FileStamp, bool)>) {
        let (hit, before, _) = self.get_if_fresh_at(key, path, wall_now());
        (hit, before)
    }

    /// Store `val` for `key` only when `before` was settled and post-read stat still matches at `now_wall`.
    pub(crate) fn store_if_settled_at(
        &mut self,
        key: &str,
        path: &Path,
        before: Option<(FileStamp, bool)>,
        now_wall: f64,
        val: T,
    ) {
        if let Some((stamp, true)) = before {
            if let Some((after_stamp, true)) = fleetd_infra::filecache::settled_file_at(path, now_wall) {
                if after_stamp == stamp {
                    self.entries.insert(key.to_owned(), (path.to_path_buf(), stamp, val));
                    return;
                }
            }
        }
        self.entries.remove(key);
    }

    /// Store `val` for `key` only when `before` was settled and post-read stat still matches.
    pub(crate) fn store_if_settled(
        &mut self,
        key: &str,
        path: &Path,
        before: Option<(FileStamp, bool)>,
        val: T,
    ) {
        self.store_if_settled_at(key, path, before, wall_now(), val);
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

pub fn aside_for_seat(global_dir: &Path, seat: &str) -> Option<String> {
    match archive_live(global_dir, seat) {
        Ok((Some(rec), None)) => Some(archive_phrase(&rec)),
        Ok(_) | Err(_) => None,
    }
}

fn read_counters_json(global_dir: &Path, session: &str) -> Result<Option<Map<String, Value>>, String> {
    let key = crate::duty::handoff::safe_session_key(session);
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
    // Whole, as the hook recorded it: the reset a refusal names can stand anywhere in it. Who prints it cuts it.
    let text = counters.get("turn-ended-text").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(err);
    Some(json!({
        "uuid": uuid,
        "at": ended,
        "error": err,
        "text": text,
    }))
}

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

/// One seat's api reading for a caller outside the Tick (`fleet seat doctor`): the Tick's fold, window, settings and hold,
/// read as the settings file stands and writing nothing. `held` is why the Tick reads none of this seat's sensors firing
/// ([`seat_hold`]); `Err` when the settings file does not read, so no default stands in for the site's own bars.
/// Seconds of proxy-usage ledger history kept in the seat-health API fold.
pub(crate) const SEATHEALTH_API_WINDOW_S: f64 = 1800.0;

pub fn standing_api_reading(global: &Path, state_root: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Result<(ApiReading, Option<String>), String> {
    use crate::host::Settings as _;
    let host = crate::duty::DutyHostSettings { global, state_root };
    let window_s = SEATHEALTH_API_WINDOW_S;
    let settings = ApiSettings::read(|key| host.get(key).ok());
    let freeze_dir = host.get("proxy.freeze_record_dir")?;
    let held = seat_hold(global, seat, record, freeze_dir.as_str().unwrap_or("freeze"), now).unwrap_or(None);
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
    let ended = session.and_then(|s| recorded_failure(global, s, now));
    let mut fold = ApiFold::new(global, window_s, 0.0);
    fold.look(now);
    let ledger = LedgerInput {
        state: fold.state(),
        why: fold.why.clone(),
        main: session.map_or(MainBinding::Unnamed, |s| MainBinding::Named(s.to_owned())),
        settings: &settings,
        provider_from_record: record.get("provider").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned),
        posted_epoch: None,
    };
    Ok((seat_api_reading(global, seat, now, ledger, ended.as_ref(), None, None, None), held))
}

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

fn api_row_ts(raw: &[u8]) -> Option<f64> {
    let row = fleetd_infra::json::decode::<Value>(raw).ok()?;
    row["ts"].as_f64().or_else(|| row["at"].as_f64()).filter(|t| t.is_finite())
}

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

    /// [`ApiFold::look`], then save the checkpoint when it is due. Returns ledger bytes folded in this call.
    pub fn read(&mut self, now: f64) -> u64 {
        let folded = self.look(now);
        let Some((cursor, state)) = self.slot.as_ref().filter(|_| self.why.is_none()) else { return folded };
        let due = self.saved.is_none_or(|(at, c)| c != *cursor && (self.save_every_s <= 0.0 || now - at >= self.save_every_s));
        if due && ledger_resume::has_ledger(&self.path) {
            ledger_resume::save(&self.ckpt, cursor, state);
            self.saved = Some((now, *cursor));
        }
        folded
    }

    /// Fold what the ledger gained since the last read (or since the checkpoint, on the first read after a start) and drop
    /// rows past the window, writing nothing. An absent ledger is no fault and holds what was read. Returns ledger bytes
    /// folded in this call.
    pub fn look(&mut self, now: f64) -> u64 {
        let floor = now - self.window_s;
        if !self.loaded {
            self.loaded = true;
            self.slot = ledger_resume::load::<ApiState>(&self.ckpt).map(|(c, mut s)| {
                s.window_s = self.window_s;
                (c, s)
            });
        }
        if !ledger_resume::has_ledger(&self.path) {
            self.why = None;
            if let Some((_, s)) = self.slot.as_mut() {
                s.prune(floor);
            }
            return 0;
        }
        let window_s = self.window_s;
        let folded = match ledger_resume::fold_resumed_since(
            &self.path,
            &mut self.slot,
            ledger_resume::window_start_with(floor, api_row_ts),
            || ApiState::new(window_s),
            |s, _, line| fold_line(s, line),
        ) {
            Ok(bytes) => {
                self.why = None;
                bytes
            }
            Err(e) => {
                self.why = Some(format!("the proxy-usage ledger {} did not read: {e}", self.path.display()));
                return 0;
            }
        };
        if let Some((_, state)) = self.slot.as_mut() {
            state.prune(floor);
        }
        folded
    }
}

pub fn seat_hold(global: &Path, seat: &str, record: &Map<String, Value>, freeze_dir: &str, now: f64) -> Result<Option<String>, String> {
    use crate::wake::rest;
    let records = crate::walldoor::Records { freeze_dir: Some(freeze_dir), ..crate::walldoor::Records::global(global) };
    let (rested, walled) = wall_hold(&records, seat, now)?;
    if rested {
        return Ok(walled);
    }
    match archive_live(global, seat) {
        Ok((Some(rec), None)) => return Ok(Some(format!("it is {}", archive_phrase(&rec)))),
        Ok((None, None)) => {}
        Ok((_, Some(_))) | Err(_) => return Err("its archive record does not read".to_owned()),
    }
    if let Some(down) = rest::down_of(record) {
        return Ok(Some(format!("it is wanted down: {}", rest::describe_down(&down))));
    }
    Ok(walled)
}

/// The one wall reader's hold ([`crate::wallstate::wall_state`]) in the words [`seat_hold`] and the Tick's cached read
/// ([`HealthReadCache::seat_hold_cached`]) both say: `(true, why)` for a rest, which answers before the archive and
/// desired-down; `(false, why)` for a wall park or a freeze, which answer after them; `Err` names a record that does not read.
fn wall_hold(records: &crate::walldoor::Records<'_>, seat: &str, now: f64) -> Result<(bool, Option<String>), String> {
    use crate::wake::rest;
    use crate::walldoor::{wall_state, Hold, WallState};
    Ok(match wall_state(records, seat, now)? {
        WallState::Open { hold: Hold::Rest(r), .. } => (true, Some(format!("it is {}", rest::phrase_named(&r, &rest::owner_names(records.global))))),
        WallState::Open { hold: Hold::Freeze(f), .. } => (false, Some(format!(
            "it is frozen: a freeze record stands, until {} (actor not recorded)",
            f.until.map_or_else(|| "thawed".to_owned(), rest::epoch_ts)
        ))),
        WallState::Due { .. } | WallState::Closed => (false, None),
    })
}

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

pub fn own_row<'c>(record: &Map<String, Value>, census: &'c crate::census::Census, seat: &str) -> Option<&'c crate::census::Row> {
    let pids = census.by_seat.get(seat)?;
    if pids.is_empty() {
        return None;
    }
    let rows: Vec<crate::lifecycle::ProcessRow> = census.rows.iter().filter(|r| pids.contains(&r.pid)).map(|r| crate::lifecycle::ProcessRow {
        pid: i64::from(r.pid), session: r.session.clone(), pane: r.pane.clone(), child: r.child, headless: r.headless, cli: r.cli,
        seat: r.seat.clone(), home: r.home.clone(), comm: Some(r.comm.clone()),
    }).collect();
    match crate::lifecycle::own_window_map(record, &rows)?.ok()?.as_slice() {
        [pid] => census.rows.iter().find(|r| i64::from(r.pid) == *pid),
        _ => None,
    }
}

/// [`own_row`] over pre-indexed `census.rows` positions for `seat`, avoiding O(census.rows) scans and record clones.
pub(crate) fn own_row_for_indices<'c>(
    record: &Map<String, Value>,
    census: &'c crate::census::Census,
    indices: &[usize],
) -> Option<&'c crate::census::Row> {
    if indices.is_empty() {
        return None;
    }
    let rows: Vec<crate::lifecycle::ProcessRow> = indices.iter().filter_map(|&i| census.rows.get(i)).map(|r| crate::lifecycle::ProcessRow {
        pid: i64::from(r.pid), session: r.session.clone(), pane: r.pane.clone(), child: r.child, headless: r.headless, cli: r.cli,
        seat: r.seat.clone(), home: r.home.clone(), comm: Some(r.comm.clone()),
    }).collect();
    match crate::lifecycle::own_window_map(record, &rows)?.ok()?.as_slice() {
        [pid] => indices.iter().filter_map(|&i| census.rows.get(i)).find(|r| i64::from(r.pid) == *pid),
        _ => None,
    }
}

/// The most of a pane's screen a hang page carries (its last characters: the newest lines).
pub const SCREEN_CHARS: usize = 3000;
/// The kernel's clock ticks a second, the unit of /proc's utime and stime (USER_HZ, 100 on every Linux ABI fleet runs).
const CLK_TCK: f64 = 100.0;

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

/// Read a small `/proc` file into a stack buffer, falling back to a heap read only if it fills the buffer.
fn read_proc_small<const N: usize>(path: &Path, buf: &mut [u8; N]) -> std::io::Result<usize> {
    // fail-open-allow: returns io::Result to /proc callers which treat Err as UNREAD, never healthy.
    let mut f = std::fs::File::open(path)?;
    let mut n = 0;
    while n < N {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn parse_proc_u64_field(raw: &[u8], prefix: &[u8]) -> Option<u64> {
    for line in raw.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(prefix) {
            let trimmed = std::str::from_utf8(rest).ok()?.trim();
            return trimmed.parse().ok();
        }
    }
    None
}

pub fn thread_sample(proc: &Path, pid: i64, tid: i64) -> Option<(u64, u64)> {
    let base = proc.join(pid.to_string()).join("task").join(tid.to_string());
    // fail-open-allow: an unread /proc file is None, which reads the hang sensor UNREAD, never a sample.
    let mut stat_buf = [0u8; 512];
    let stat_n = read_proc_small(&base.join("stat"), &mut stat_buf).ok()?;
    let stat_owned;
    let stat: &[u8] = if stat_n < stat_buf.len() {
        &stat_buf[..stat_n]
    } else {
        // fail-open-allow: an unread /proc stat is None, which reads the hang sensor UNREAD.
        stat_owned = std::fs::read(base.join("stat")).ok()?;
        &stat_owned
    };
    let close = stat.iter().rposition(|b| *b == b')')?;
    let rest = String::from_utf8_lossy(stat.get(close + 2..)?);
    let mut f = rest.split_whitespace();
    let ticks = f.nth(11)?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?;
    let mut status_buf = [0u8; 4096];
    let status_n = read_proc_small(&base.join("status"), &mut status_buf).ok()?;
    let vol = if status_n < status_buf.len() {
        parse_proc_u64_field(&status_buf[..status_n], b"voluntary_ctxt_switches:")?
    } else {
        // fail-open-allow: an unread /proc status is None, which reads the hang sensor UNREAD.
        let status = std::fs::read_to_string(base.join("status")).ok()?;
        status.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?.trim().parse().ok()?
    };
    Some((ticks, vol))
}

#[derive(Debug, Clone)]
pub struct HangSettings {
    pub enabled: bool,
    pub cpu_share: f64,
    pub min_sleeps_per_s: f64,
    pub confirm_s: f64,
}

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

/// Each live thread of a process and its own `write_bytes` (`/proc/<pid>/task/<tid>/io`): the bytes it caused to be
/// sent to the storage layer, real disk. `wchar` would also count pipes, sockets and tmpfs, so a chatty CLI would
/// read as a disk writer it is not. The process's own file, `/proc/<pid>/io`, is not read: the kernel adds to it
/// the lifetime total of every child the process reaps, so a tool that wrote 3.7 GB and ended read as a 12 MB/s
/// burst of the CLI. None when the live thread set or any live counter cannot be read.
pub fn thread_writes(proc: &Path, pid: i64) -> Option<BTreeMap<u64, u64>> {
    // fail-open-allow: an unread task folder is None, which reads the write sensor UNREAD, never a zero rate.
    let tasks = std::fs::read_dir(proc.join(pid.to_string()).join("task")).ok()?;
    let mut got = BTreeMap::new();
    let mut buf = [0u8; 512];
    for entry in tasks {
        let t = entry.ok()?;
        let tid = t.file_name().to_str()?.parse().ok()?;
        // Only a vanished thread can be omitted, whatever its read answered (one that ends between the open and the read
        // answers ESRCH). Dropping a live thread on a failed read would count zero now and its entire lifetime when its
        // counter next reads.
        // fail-open-allow: a failed read of a live thread makes the whole look None, so the sensor reads UNREAD.
        let io_path = t.path().join("io");
        let n = match read_proc_small(&io_path, &mut buf) {
            Ok(n) => n,
            Err(_) if matches!(t.path().try_exists(), Ok(false)) => continue,
            Err(_) => return None,
        };
        let bytes = if n < buf.len() {
            parse_proc_u64_field(&buf[..n], b"write_bytes:")?
        } else {
            // fail-open-allow: a failed read of a live thread's /proc io makes the whole look None (UNREAD).
            let raw = match std::fs::read_to_string(&io_path) {
                Ok(raw) => raw,
                Err(_) if matches!(t.path().try_exists(), Ok(false)) => continue,
                Err(_) => return None,
            };
            raw.lines().find_map(|l| l.strip_prefix("write_bytes:"))?.trim().parse().ok()?
        };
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

/// The write sensor's held state: each seat's last [`thread_writes`] of its CLI process (pid and starttime) and when it was read.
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
        fleetd_infra::heap::Reading::new("seats.health.api_fold", "health_read.rs:ApiFold::slot", "30m window of proxy-usage rows")
            .of(rows, state)
    }
}

/// Directory-stamp-indexed transcript resolver shared across seats in one `HealthReadCache`.
///
/// Many seats share a symlinked `projects/` folder (e.g. 18 live Claude seats pointing to a 957-dir
/// `projects/` tree). Scanning all subdirs once per seat per tick costs ~35,000 `lstat` syscalls/tick.
/// Instead, each canonical `projects/` folder is refreshed AT MOST ONCE per pass (statting subdirs once
/// and noting which subdirs' `FileStamp` changed or remain unsettled), while each seat keeps only the
/// project folder names known to hold `<session>.jsonl(.zst)` and checks newly changed subdirs + its
/// known folders' live mtimes. Semantics are 100% identical to `fleetd_infra::transcript::newest_transcript`.
#[derive(Debug, Default)]
struct ProjectsDirState {
    dir_stamp: Option<FileStamp>,
    subdirs: BTreeMap<std::ffi::OsString, Option<FileStamp>>,
    pass_seq: u64,
    changed_subdirs: Vec<std::ffi::OsString>,
}

#[derive(Debug)]
struct SeatTranscriptState {
    canon_projects: PathBuf,
    session: String,
    slugs: Vec<std::ffi::OsString>,
    scanned_pass: u64,
}

#[derive(Debug, Default)]
struct TranscriptIndex {
    projects_dirs: BTreeMap<PathBuf, ProjectsDirState>,
    canon_cache: BTreeMap<PathBuf, (u64, PathBuf)>,
    seats: BTreeMap<String, SeatTranscriptState>,
}

impl TranscriptIndex {
    fn in_folder(folder: &Path, session: &str) -> Option<(PathBuf, std::fs::Metadata)> {
        let plain = folder.join(format!("{session}.jsonl"));
        if let Ok(meta) = std::fs::symlink_metadata(&plain) {
            if meta.file_type().is_file() {
                return Some((plain, meta));
            }
        }
        let packed = folder.join(format!("{session}.jsonl.zst"));
        if let Ok(meta) = std::fs::symlink_metadata(&packed) {
            if meta.file_type().is_file() {
                return Some((packed, meta));
            }
        }
        None
    }

    fn resolve_canon(&mut self, projects_dir: &Path, pass_seq: u64) -> Option<PathBuf> {
        if let Some((seq, canon)) = self.canon_cache.get(projects_dir) {
            if *seq == pass_seq {
                return Some(canon.clone());
            }
        }
        let canon = std::fs::canonicalize(projects_dir).ok()?;
        self.canon_cache.insert(projects_dir.to_path_buf(), (pass_seq, canon.clone()));
        Some(canon)
    }

    fn refresh_projects_dir(&mut self, canon: &Path, pass_seq: u64, now_wall: f64) -> bool {
        let entry = self.projects_dirs.entry(canon.to_path_buf()).or_default();
        if entry.pass_seq == pass_seq {
            return true;
        }
        let Ok(dir_md) = std::fs::symlink_metadata(canon) else {
            self.projects_dirs.remove(canon);
            return false;
        };
        let dir_stamp = FileStamp::from_meta(&dir_md);
        let dir_settled = dir_stamp.settled_at(now_wall);
        if !dir_settled || entry.dir_stamp != Some(dir_stamp) {
            let Ok(rd) = std::fs::read_dir(canon) else {
                self.projects_dirs.remove(canon);
                return false;
            };
            let mut present: BTreeSet<std::ffi::OsString> = BTreeSet::new();
            for item in rd.flatten() {
                let name = item.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                present.insert(name);
            }
            entry.subdirs.retain(|k, _| present.contains(k));
            for name in present {
                entry.subdirs.entry(name).or_insert(None);
            }
            entry.dir_stamp = dir_settled.then_some(dir_stamp);
        }
        entry.changed_subdirs.clear();
        for (name, prev_stamp) in &mut entry.subdirs {
            let sub = canon.join(name);
            match std::fs::symlink_metadata(&sub) {
                Ok(md) => {
                    let st = FileStamp::from_meta(&md);
                    let settled = st.settled_at(now_wall);
                    if !settled || *prev_stamp != Some(st) {
                        entry.changed_subdirs.push(name.clone());
                        *prev_stamp = settled.then_some(st);
                    }
                }
                Err(_) => {
                    entry.changed_subdirs.push(name.clone());
                    *prev_stamp = None;
                }
            }
        }
        entry.pass_seq = pass_seq;
        true
    }

    fn newest_transcript_cached(
        &mut self,
        seat: &str,
        home: &str,
        session: &str,
        pass_seq: u64,
        now_wall: f64,
    ) -> Option<PathBuf> {
        let projects_dir = Path::new(home).join("projects");
        let canon = self.resolve_canon(&projects_dir, pass_seq)?;
        if !self.refresh_projects_dir(&canon, pass_seq, now_wall) {
            self.seats.remove(seat);
            return None;
        }
        let dir_state = self.projects_dirs.get(&canon)?;
        let contiguous = self.seats.get(seat).is_some_and(|st| {
            st.canon_projects == canon
                && st.session == session
                && (st.scanned_pass == pass_seq || st.scanned_pass.saturating_add(1) == pass_seq)
        });
        let slugs = if contiguous {
            let st = self.seats.get_mut(seat).expect("checked contiguous");
            if st.scanned_pass != pass_seq {
                for slug in &dir_state.changed_subdirs {
                    if Self::in_folder(&canon.join(slug), session).is_some() && !st.slugs.contains(slug) {
                        st.slugs.push(slug.clone());
                    }
                }
                st.scanned_pass = pass_seq;
            }
            &mut st.slugs
        } else {
            let mut slugs = Vec::new();
            for slug in dir_state.subdirs.keys() {
                if Self::in_folder(&canon.join(slug), session).is_some() {
                    slugs.push(slug.clone());
                }
            }
            self.seats.insert(
                seat.to_owned(),
                SeatTranscriptState {
                    canon_projects: canon.clone(),
                    session: session.to_owned(),
                    slugs,
                    scanned_pass: pass_seq,
                },
            );
            &mut self.seats.get_mut(seat).expect("just inserted").slugs
        };

        let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
        let mut keep = Vec::with_capacity(slugs.len());
        for slug in slugs.iter() {
            let folder = projects_dir.join(slug);
            let Some((candidate, meta)) = Self::in_folder(&folder, session) else { continue };
            keep.push(slug.clone());
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if newest.as_ref().is_none_or(|(best, _)| mtime > *best) {
                newest = Some((mtime, candidate));
            }
        }
        *slugs = keep;
        newest.map(|(_, path)| path)
    }

    fn remove_seat(&mut self, seat: &str) {
        self.seats.remove(seat);
    }

    fn prune(&mut self, active_seats: &BTreeSet<String>, pass_seq: u64) {
        self.seats.retain(|seat, _| active_seats.contains(seat));
        self.projects_dirs.retain(|_, d| d.pass_seq == pass_seq);
        self.canon_cache.retain(|_, (seq, _)| *seq == pass_seq);
    }

    fn len(&self) -> usize {
        self.seats.len() + self.projects_dirs.len()
    }

    fn heap_bytes(&self) -> usize {
        use fleetd_infra::heap::HeapSize;
        let dirs_b: usize = self.projects_dirs.iter().map(|(k, v)| {
            k.heap_bytes() + v.subdirs.len() * 64 + v.changed_subdirs.len() * 48
        }).sum();
        let seats_b: usize = self.seats.iter().map(|(k, v)| {
            k.heap_bytes() + v.canon_projects.heap_bytes() + v.session.heap_bytes() + v.slugs.len() * 48
        }).sum();
        dirs_b + seats_b
    }
}

/// Instance-owned stat-keyed cache for `healthtick::Tick`'s per-seat JSON state files (seat records,
/// rest records, freeze records, archive records, reflex-state counters, fold-transition receipts,
/// transcript index, and handstop transcript cuts). Strictly pruned to the active seat/session set at the end of every pass.
#[derive(Debug, Default)]
pub(crate) struct HealthReadCache {
    seats: StatCache<Arc<Map<String, Value>>>,
    rests: StatCache<crate::wake::rest::RestRecord>,
    freezes: StatCache<crate::lifecycle::FreezeRecord>,
    archives: StatCache<Option<String>>,
    counters: StatCache<Arc<Map<String, Value>>>,
    folds: StatCache<(FoldReceipt, Value)>,
    handstops: StatCache<Option<f64>>,
    transcripts: TranscriptIndex,
}

impl HealthReadCache {
    pub(crate) fn seat_record(
        &mut self,
        register: &crate::record::Register,
        seat: &str,
    ) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        cached_seat_record(&mut self.seats, register, seat)
    }

    /// Cached equivalent of `seat_hold`: stat-caches parsed rest, freeze, and archive records per seat while still
    /// evaluating expiry (`rest::over`, `freeze.until`) at the live `now` every pass, and uses caller-resolved
    /// `owners` (`rest::owner_names`) and `now_wall` so `settings.json` is never re-queried per seat.
    /// Returns `(hold_result, archive_known_absent)` so the api sensor can skip a duplicate archive lookup when
    /// `seat_hold_cached` already proved no live archive stands.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seat_hold_cached(
        &mut self,
        global: &Path,
        rest_dir: &Path,
        seat: &str,
        record: &Map<String, Value>,
        freeze_dir: &str,
        owners: &[String],
        now: f64,
        now_wall: f64,
    ) -> (Result<Option<String>, String>, bool) {
        use crate::wake::{read, rest};
        // 1. Rest record (highest precedence; cached parsed RestRecord, live expiry evaluated at `now`).
        if crate::record::valid_name(seat) && !matches!(seat, "." | "..") {
            let rest_path = crate::lifecycle::rest_path_in(rest_dir, seat);
            let (rest_hit, rest_before, rest_missing) = self.rests.get_if_fresh_at(seat, &rest_path, now_wall);
            let rest_rec = if let Some(r) = rest_hit {
                Some(r)
            } else if rest_missing {
                self.rests.remove(seat);
                None
            } else {
                match read::rest_record_in(rest_dir, seat) {
                    crate::wake::Reader::Unknown(why) => {
                        self.rests.remove(seat);
                        return (Err(format!("its rest record does not read: {why}")), false);
                    }
                    crate::wake::Reader::Absent => {
                        self.rests.remove(seat);
                        None
                    }
                    crate::wake::Reader::Read(r) => {
                        self.rests.store_if_settled(seat, &rest_path, rest_before, r.clone());
                        Some(r)
                    }
                }
            };
            if let Some(r) = rest_rec {
                if r.ended.is_none() && !rest::over(&r, now) {
                    return (Ok(Some(format!("it is {}", rest::phrase_named(&r, owners)))), false);
                }
            }
        }

        // 2. Freeze record (stat-cached parsed FreezeRecord, live expiry evaluated at `now`; applied after archive & down).
        let walled = if !crate::lifecycle::valid_seat_name(seat) {
            return (Err(format!("its freeze record does not read: invalid freeze seat name {seat:?}")), false);
        } else {
            let freeze_path = crate::lifecycle::freeze_path(global, freeze_dir, seat);
            let (fr_hit, fr_before, fr_missing) = self.freezes.get_if_fresh_at(seat, &freeze_path, now_wall);
            let freeze_rec = if let Some(f) = fr_hit {
                Some(f)
            } else if fr_missing {
                self.freezes.remove(seat);
                None
            } else {
                match crate::lifecycle::read_freeze(global, freeze_dir, seat) {
                    (_, Some(why)) => {
                        self.freezes.remove(seat);
                        return (Err(format!("its freeze record does not read: {why}")), false);
                    }
                    (Some(f), None) => {
                        self.freezes.store_if_settled(seat, &freeze_path, fr_before, f.clone());
                        Some(f)
                    }
                    (None, None) => {
                        self.freezes.remove(seat);
                        None
                    }
                }
            };
            freeze_rec.and_then(|f| {
                (!f.until.is_some_and(|u| u <= now)).then(|| format!(
                    "it is frozen: a freeze record stands, until {} (actor not recorded)",
                    f.until.map_or_else(|| "thawed".to_owned(), rest::epoch_ts)
                ))
            })
        };

        // 3. Archive record (single symlink_metadata on missing files).
        let arch_path = crate::record::archive_path(global, seat);
        let (arch_hit, arch_before, arch_missing) = self.archives.get_if_fresh_at(seat, &arch_path, now_wall);
        if let Some(cached_phrase) = arch_hit {
            if let Some(phrase) = cached_phrase {
                return (Ok(Some(format!("it is {phrase}"))), false);
            }
        } else if arch_missing {
            self.archives.remove(seat);
        } else {
            match archive_live(global, seat) {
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
            }
        }

        if let Some(down) = rest::down_of(record) {
            return (Ok(Some(format!("it is wanted down: {}", rest::describe_down(&down)))), true);
        }
        (Ok(walled), true)
    }

    /// Stat-cached [`crate::handstop::cut`] for a live Claude seat: resolves the transcript path via the
    /// directory-stamp-indexed [`TranscriptIndex`] (sharing one `projects/` scan per pass across seats)
    /// and skips re-reading 256 KB of an unchanged transcript.
    pub(crate) fn handstop_cut_cached(
        &mut self,
        seat: &str,
        record: &Map<String, Value>,
        now: f64,
        pass_seq: u64,
        now_wall: f64,
    ) -> Option<(f64, PathBuf)> {
        if !crate::duty::claude_harness(record) {
            self.handstops.remove(seat);
            self.transcripts.remove_seat(seat);
            return None;
        }
        let word = |k: &str| record.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        let (Some(home), Some(session)) = (word("config_home"), word("session")) else {
            self.handstops.remove(seat);
            self.transcripts.remove_seat(seat);
            return None;
        };
        let path = self.transcripts.newest_transcript_cached(seat, home, session, pass_seq, now_wall)?;
        let (hit, before, missing) = self.handstops.get_if_fresh_at(seat, &path, now_wall);
        if let Some(cut_at) = hit {
            return cut_at.filter(|at| now - at < crate::handstop::NEWS_S).map(|at| (at, path));
        }
        if missing {
            self.handstops.remove(seat);
            return None;
        }
        match crate::handstop::cut_at_path(&path, now) {
            Ok(cut_at) => {
                self.handstops.store_if_settled_at(seat, &path, before, now_wall, cut_at);
                cut_at.map(|at| (at, path))
            }
            Err(()) => {
                self.handstops.remove(seat);
                None
            }
        }
    }

    pub(crate) fn recorded_failure_cached(&mut self, global: &Path, session: &str, now: f64) -> Option<Value> {
        if session.trim().is_empty() {
            return None;
        }
        let key = crate::duty::handoff::safe_session_key(session);
        let path = global.join(".state").join("reflex-state").join(&key).join("counters.json");
        let (hit, before, missing) = self.counters.get_if_fresh_at(&key, &path, wall_now());
        if let Some(counters) = hit {
            return recorded_failure_from_counters(&counters, now);
        }
        if missing {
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
        let (hit, before, missing) = self.folds.get_if_fresh_at(&cache_key, &path, wall_now());
        if let Some(got) = hit {
            return Ok(Some(got));
        }
        if missing {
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
        pass_seq: u64,
    ) {
        self.seats.retain_keys(active_seats);
        self.rests.retain_keys(active_seats);
        self.freezes.retain_keys(active_seats);
        self.archives.retain_keys(active_seats);
        self.counters.retain_keys(active_counter_keys);
        self.folds.retain_keys(active_fold_keys);
        self.handstops.retain_keys(active_seats);
        self.transcripts.prune(active_seats, pass_seq);
    }

    pub(crate) fn counter_key(session: &str) -> String {
        crate::duty::handoff::safe_session_key(session)
    }

    pub(crate) fn fold_key(seat: &str, session: &str) -> String {
        format!("{seat}\0{session}")
    }

    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, sampled, HeapSize};
        let total = self.seats.len()
            + self.rests.len()
            + self.freezes.len()
            + self.archives.len()
            + self.counters.len()
            + self.folds.len()
            + self.handstops.len()
            + self.transcripts.len();
        let seats_b = sampled(self.seats.entries.len(), self.seats.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + bytes_of(v.as_ref()) as usize
        });
        let rests_b = sampled(self.rests.entries.len(), self.rests.entries.iter(), |(k, (p, _, r))| {
            k.heap_bytes() + p.heap_bytes() + r.seat.heap_bytes() + r.by.heap_bytes() + r.because.heap_bytes() + r.role.heap_bytes()
        });
        let freezes_b = sampled(self.freezes.entries.len(), self.freezes.entries.iter(), |(k, (p, _, f))| {
            k.heap_bytes() + p.heap_bytes() + f.seat.heap_bytes()
        });
        let counters_b = sampled(self.counters.entries.len(), self.counters.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + bytes_of(v.as_ref()) as usize
        });
        let archives_b = sampled(self.archives.entries.len(), self.archives.entries.iter(), |(k, (p, _, v))| {
            k.heap_bytes() + p.heap_bytes() + v.heap_bytes()
        });
        let folds_b = sampled(self.folds.entries.len(), self.folds.entries.iter(), |(k, (p, _, (r, v)))| {
            k.heap_bytes() + p.heap_bytes() + r.new_session.heap_bytes() + bytes_of(v) as usize
        });
        let handstops_b = sampled(self.handstops.entries.len(), self.handstops.entries.iter(), |(k, (p, _, _))| {
            k.heap_bytes() + p.heap_bytes()
        });
        let bytes = (seats_b + rests_b + freezes_b + counters_b + archives_b + folds_b + handstops_b + self.transcripts.heap_bytes()) as u64;
        fleetd_infra::heap::Reading::new(
            "seats.health.read_cache",
            "health_read.rs:HealthReadCache",
            "stat-keyed seat/rest/freeze/archive/counters/fold/handstop records bounded by registered seats",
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
        self.with_census(duty, fallback, |c| mains_of(c, seat, record))
    }
}

/// The pids of `seat`'s own window (crate::lifecycle::own_window) among the processes `c` files under it; none where the
/// census files none or the evidence proves no one window.
pub(crate) fn mains_of(c: &crate::census::Census, seat: &str, record: &Map<String, Value>) -> Vec<i64> {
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
    let rows: Vec<crate::lifecycle::ProcessRow> = c.rows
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
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Vec::new();
    }
    let Ok(rec) = serde_json::from_value::<crate::SeatRecord>(Value::Object(record.clone())) else {
        return Vec::new();
    };
    crate::lifecycle::own_window(&rec, &rows).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RestorePerms(Vec<PathBuf>);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for p in &self.0 {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    // danger: reached-people: caching None on a failed transcript read hides a live Esc cut until mtime/size changes or daemon restart, leaving a cut seat stuck un-nudged.
    #[test]
    fn handstop_cut_cached_does_not_cache_failed_transcript_read() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "fleet-handstop-cache-err-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let config_home = root.join("home");
        let proj = config_home.join("projects").join("p");
        std::fs::create_dir_all(&proj).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().expect("a clock").as_unix_f64();
        let cut_at = (now - 700.0).trunc();
        let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(cut_at as i64, 0)
            .expect("stamp")
            .format_utc_seconds();
        let cut_body = format!(
            "{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"role": "assistant", "content": [], "stop_reason": "end_turn"}}),
        );

        let transcript = proj.join("esc-err.jsonl");
        let empty_transcript = proj.join("esc-empty.jsonl");
        let evict_transcript = proj.join("esc-evict.jsonl");
        std::fs::write(&transcript, &cut_body).unwrap();
        std::fs::write(&empty_transcript, "").unwrap();
        std::fs::write(&evict_transcript, &cut_body).unwrap();

        let _restore = RestorePerms(vec![transcript.clone(), evict_transcript.clone()]);
        std::fs::set_permissions(&transcript, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Advance now_wall past RACY_S (2s) so FileStamp::settled_at(now_wall) is true without sleeping.
        let now_wall = wall_now() + 10.0;
        assert!(
            fleetd_infra::filecache::settled_file_at(&transcript, now_wall).is_some_and(|(_, s)| s),
            "unreadable transcript must be settled so get_if_fresh_at sees missing=false and settled=true",
        );

        let seat_rec = |session: &str| {
            let mut rec = Map::new();
            rec.insert("harness".to_owned(), Value::String(crate::recipe::CLAUDE_NATIVE.to_owned()));
            rec.insert("config_home".to_owned(), Value::String(config_home.to_string_lossy().into_owned()));
            rec.insert("session".to_owned(), Value::String(session.to_owned()));
            rec
        };
        let rec_err = seat_rec("esc-err");
        let rec_empty = seat_rec("esc-empty");
        let rec_evict = seat_rec("esc-evict");

        let mut cache = HealthReadCache::default();

        // 1. Unreadable transcript: cut_at_path returns Err(()), handstop_cut_cached returns None and MUST NOT populate handstops cache.
        assert_eq!(crate::handstop::cut_at_path(&transcript, now), Err(()));
        assert!(cache.handstop_cut_cached("s-err", &rec_err, now, 1, now_wall).is_none());
        assert_eq!(
            cache.handstops.len(),
            0,
            "failed transcript read must not populate handstops cache with None",
        );
        // Restoring read permission must immediately surface the cut on the next call.
        std::fs::set_permissions(&transcript, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(crate::handstop::cut_at_path(&transcript, now), Ok(Some(cut_at)));
        assert_eq!(
            cache.handstop_cut_cached("s-err", &rec_err, now, 2, now_wall),
            Some((cut_at, transcript.clone())),
        );

        // 2. Readable empty transcript (no cut): cut_at_path returns Ok(None), handstop_cut_cached returns None and IS cached as None.
        assert_eq!(crate::handstop::cut_at_path(&empty_transcript, now), Ok(None));
        assert!(cache.handstop_cut_cached("s-empty", &rec_empty, now, 2, now_wall).is_none());
        assert_eq!(
            cache.handstops.get_if_fresh_at("s-empty", &empty_transcript, now_wall).0,
            Some(None),
            "readable transcript with no cut must still be cached as None",
        );

        // 3. Previously cached cut is evicted (not retained or replaced with None) if a later read fails.
        assert_eq!(
            cache.handstop_cut_cached("s-evict", &rec_evict, now, 2, now_wall),
            Some((cut_at, evict_transcript.clone())),
        );
        assert_eq!(
            cache.handstops.get_if_fresh_at("s-evict", &evict_transcript, now_wall).0,
            Some(Some(cut_at)),
        );
        std::fs::set_permissions(&evict_transcript, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(cache.handstop_cut_cached("s-evict", &rec_evict, now, 3, now_wall).is_none());
        assert!(
            !cache.handstops.entries.contains_key("s-evict"),
            "failed transcript read must evict any prior cached entry",
        );

        std::fs::set_permissions(&evict_transcript, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn transcript_index_tracks_existing_subdir_creation_new_subdir_and_pack() {
        let root = std::env::temp_dir().join(format!("g5-tx-idx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let p_a = root.join("home/projects/proj-a");
        let p_b = root.join("home/projects/proj-b");
        std::fs::create_dir_all(&p_a).unwrap();
        std::fs::create_dir_all(&p_b).unwrap();
        let home = root.join("home").to_string_lossy().into_owned();
        let sess = "sess-idx";
        let f_a = p_a.join(format!("{sess}.jsonl"));
        std::fs::write(&f_a, "{}\n").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        std::fs::OpenOptions::new().write(true).open(&f_a).unwrap().set_modified(past).unwrap();

        let mut idx = TranscriptIndex::default();
        let now_wall = wall_now() + 10.0;
        assert_eq!(idx.newest_transcript_cached("s1", &home, sess, 1, now_wall), Some(f_a.clone()));
        assert_eq!(idx.newest_transcript_cached("s1", &home, sess, 2, now_wall), Some(f_a.clone()));

        // Newer file created inside an EXISTING sibling subdir must be discovered on the next pass.
        let f_b = p_b.join(format!("{sess}.jsonl"));
        std::fs::write(&f_b, "{}\n").unwrap();
        assert_eq!(idx.newest_transcript_cached("s1", &home, sess, 3, now_wall + 10.0), Some(f_b.clone()));

        // Brand-new project subdir with newer transcript must be discovered too.
        let p_c = root.join("home/projects/proj-c");
        std::fs::create_dir_all(&p_c).unwrap();
        let f_c = p_c.join(format!("{sess}.jsonl"));
        std::fs::write(&f_c, "{}\n").unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::OpenOptions::new().write(true).open(&f_c).unwrap().set_modified(future).unwrap();
        assert_eq!(idx.newest_transcript_cached("s1", &home, sess, 4, now_wall + 20.0), Some(f_c.clone()));

        // Packing plain `.jsonl` -> `.jsonl.zst` keeps resolving to the packed twin.
        std::fs::remove_file(&f_c).unwrap();
        let f_c_zst = p_c.join(format!("{sess}.jsonl.zst"));
        std::fs::write(&f_c_zst, b"zst").unwrap();
        std::fs::OpenOptions::new().write(true).open(&f_c_zst).unwrap().set_modified(future).unwrap();
        assert_eq!(idx.newest_transcript_cached("s1", &home, sess, 5, now_wall + 30.0), Some(f_c_zst));

        let _ = std::fs::remove_dir_all(&root);
    }
}
