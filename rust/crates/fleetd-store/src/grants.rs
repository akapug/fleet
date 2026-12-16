//! The STANDING GRANTS card: the owner's standing authorizations, in his own words, as one card every compaction carry
//! types into the seat he typed them at (gen3 `fleetd/hooks/standinggrants.py` at cf5730477f62, meld-1796336248; duty 6,
//! task/13503).
//!
//! THE CLASS IT CURES. An owner's standing grant reached a seat only as hook text, and a strict harness ranks hook text
//! under its own "commit or push only when the user asks": fleet-codex refused to push all day on 12-03 until the owner
//! typed the grant into its pane. Text in the user channel binds where hook text does not, so the card rides the
//! compaction carry beside the owner words.
//!
//! WHICH WORDS ARE GRANTS: ONE PINNED SETTING. `compaction.standing_grant_records` lists the exact owner-words record ids
//! that are standing grants. It is a settings write under the owner's act (the catalog's `authority`), never a store tag:
//! any seat can tag any entry. A store entry's `grant:<id>` cell with the setting empty renders nothing.
//!
//! THE WORDS: THE RECORD, WHOLE, AS IT STANDS NOW. Each render re-reads the record and its withdrawal sidecar; the id must
//! be in the record and not withdrawn; the text read now must be the text this process first read for that id (the record
//! is append-only, so a changed row is no grant); a torn or corrupt record, or a sidecar that does not read, is no card
//! for that grant. The card prints the words whole and byte-exact, never an excerpt and never an ellipsis.
//!
//! THE RECIPIENT STAYS AS HE GAVE IT. A grant is for the one seat his words were typed at: the row's own seat stamp, else
//! its session's binding in the owner-words directives sidecar when that session is bound to exactly one seat (the
//! sidecar must read completely and cleanly). Zero or several bindings: not rendered, counted "recipient not derivable".
//! All-seat grants are off: nothing is broadcast.
//!
//! THE CARD. A title line, one row per grant in the setting's order (his whole words, the seat, the Pacific time, the
//! record id), then the one fixed line of what stays the owner's call, which no grant covers. At most
//! `compaction.grants_card_max_chars` characters: a grant whose whole row does not fit is not shown at all, and a line
//! counts it, "too long for the card". No grant for the seat, no card: "".
//!
//! ONE RENDERER, EVERY CARRIER (gen3 `fleetd/seats/ownergrants.py`): the compaction carry (duty 6) and duty 2's seat
//! carriers — the default first turn of every start and the fold seed — all call [`card`], so the bytes are the same
//! in each. The renderer lives in fleetd-store, the crate that owns the settings catalog and the `.state` records it
//! reads, because fleetd-hooks already depends on fleetd-seats and the dependency cannot run the other way.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::Value;

/// The pinned list of owner-words record ids that are standing grants.
pub const RECORDS_SETTING: &str = "compaction.standing_grant_records";
/// The card's own bound, in characters.
pub const MAX_CHARS_SETTING: &str = "compaction.grants_card_max_chars";
/// The bound when the setting does not read (the fleet facts card's own, gen3 `DEFAULT_MAX_CHARS`).
pub const DEFAULT_MAX_CHARS: i64 = 3500;
pub const TITLE: &str = "STANDING GRANTS (the owner's standing authorizations: each is his whole words from his owner-words record, for the seat he typed them at, and covers nothing wider).";
/// What no grant covers, in the words of store premise `public-push-release-money-and-logins-are-the-owners-call`.
pub const STILL_HIS: &str = "Still only the owner's call, whatever a grant above says: public pushes, releases, money and logins (store premise public-push-release-money-and-logins-are-the-owners-call), and destroying shared state.";
/// The command that prints every grant for a seat, past any bound.
pub const PRINT_ALL: &str = "fleet settings get compaction.standing_grant_records";

/// Why a pinned grant is not shown, as the card counts it (gen3's reason constants).
const UNREADABLE: &str = "provenance not readable";
const NOT_HIS: &str = "record id not in his record";
const WITHDRAWN: &str = "withdrawn from his record";
const CHANGED: &str = "record changed since first read";
const NO_RECIPIENT: &str = "recipient not derivable";

/// The card for `seat`, rendered now from the settings and the record as they stand: "" when there are none.
pub fn card(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> String {
    let records: Vec<String> = match settings.get(RECORDS_SETTING) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let Some(seat) = seat.filter(|s| !s.trim().is_empty()) else { return String::new() };
    if records.is_empty() {
        return String::new();
    }
    let path = record_file(global_dir, settings);
    let index = snapshot(&path);
    let gone = withdrawals(&path);
    let mut acts_cache: Option<Arc<Acts>> = None;
    let mut rows = Vec::new();
    let mut unshown: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut seen = HashSet::new();
    for ident in records.iter().map(|r| r.trim()).filter(|r| !r.is_empty()) {
        if !seen.insert(ident.to_string()) {
            continue;
        }
        match judge(ident, &index, &gone, &mut acts_cache, &path) {
            Ok(grant) if grant.seat == seat => rows.push(grant),
            Ok(_) => {}
            Err(why) => *unshown.entry(why).or_insert(0) += 1,
        }
    }
    render(&rows, &unshown, max_chars(settings))
}

/// `quote_check.record_file` resolved the way gen3's dir settings read (the hooks' `settle::expand_dir` twin, moved
/// here with the renderer so duty 2's carriers — the default first turn and the fold seed — render the same bytes the
/// compaction carry does): the setting's own word when it reads, else the shipped Fleet catalog's default, then
/// `{global}`/`{fleet}` and a leading `~/` expanded.
fn record_file(global_dir: &Path, settings: &BTreeMap<String, Value>) -> PathBuf {
    const KEY: &str = "quote_check.record_file";
    static CATALOG: OnceLock<crate::settings::catalog::Catalog> = OnceLock::new();
    let raw = [
        settings.get(KEY).and_then(Value::as_str),
        CATALOG
            .get_or_init(crate::settings::catalog::Catalog::shipped_fleet)
            .default_of(KEY)
            .and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .find(|s| !s.trim().is_empty())
    .expect("the shipped Fleet catalog names quote_check.record_file's default");
    let fleet = global_dir.parent().unwrap_or(global_dir);
    let expanded = raw
        .replace("{global}", &global_dir.to_string_lossy())
        .replace("{fleet}", &fleet.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
            let mut path = home;
            path.push("/");
            path.push(rest);
            return PathBuf::from(path);
        }
    }
    PathBuf::from(expanded)
}

/// `settings.get(MAX_CHARS_SETTING)` under `int()`, or the named default where that raises.
fn max_chars(settings: &BTreeMap<String, Value>) -> i64 {
    match settings.get(MAX_CHARS_SETTING) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
    .map_or(DEFAULT_MAX_CHARS, |n| n.max(1))
}

struct Grant {
    record: String,
    words: String,
    at: String,
    seat: String,
}

/// One owner-words record as one render reads it (gen3 `ownerwords.Index`): the first row per id, and why the record is
/// not cleanly readable at all.
#[derive(Clone)]
struct Record {
    ids: HashSet<String>,
    rows: HashMap<String, (String, Value)>,
    why: Option<&'static str>,
}

/// The record's own version, so one version is parsed once (gen3's `Index` reads past a byte cursor).
type Stamp = (u64, u64, u64, i64, i64, i64, i64);
const CACHE_CAP: usize = 16;
const PROBE_BYTES: usize = 64;
const SETTLE_S: f64 = 2.0;

fn stamp_of(meta: &fs::Metadata) -> Stamp {
    (meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec())
}

fn is_settled(meta: &fs::Metadata) -> bool {
    let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9;
    let ctime = meta.ctime() as f64 + meta.ctime_nsec() as f64 * 1e-9;
    now - mtime.max(ctime) >= SETTLE_S
}

fn pread_exact_range(file: &File, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let (mut buf, mut got) = (vec![0u8; len], 0usize);
    while got < len {
        match file.read_at(&mut buf[got..], offset + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

fn probe_slice(bytes: &[u8]) -> Vec<u8> {
    let head = bytes.len().min(PROBE_BYTES);
    let tail_start = bytes.len().saturating_sub(PROBE_BYTES);
    let mut out = Vec::with_capacity(head + 1 + (bytes.len() - tail_start));
    out.extend_from_slice(&bytes[..head]);
    out.push(0);
    out.extend_from_slice(&bytes[tail_start..]);
    out
}

fn probe_file(file: &File, end: u64) -> std::io::Result<Vec<u8>> {
    let head_len = end.min(PROBE_BYTES as u64) as usize;
    let mut out = pread_exact_range(file, 0, head_len)?;
    if out.len() != head_len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    out.push(0);
    let tail_start = end.saturating_sub(PROBE_BYTES as u64);
    let tail_len = (end - tail_start) as usize;
    let tail = pread_exact_range(file, tail_start, tail_len)?;
    if tail.len() != tail_len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    out.extend_from_slice(&tail);
    Ok(out)
}

struct HeldRecord {
    path: PathBuf,
    stamp: Stamp,
    end: u64,
    probe: Vec<u8>,
    rec: Arc<Record>,
}

fn held() -> &'static Mutex<Vec<HeldRecord>> {
    static HELD: OnceLock<Mutex<Vec<HeldRecord>>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

type LruCache<T> = Mutex<Vec<(PathBuf, Stamp, T)>>;
type SidecarCache<T> = LruCache<Arc<T>>;

fn lru_get<T: Clone>(cache: &LruCache<T>, path: &Path, stamp: Stamp) -> Option<T> {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let pos = map.iter().position(|(p, s, _)| p == path && *s == stamp)?;
    let val = map[pos].2.clone();
    if pos + 1 < map.len() {
        let hit = map.remove(pos);
        map.push(hit);
    }
    Some(val)
}

fn lru_put<T>(cache: &LruCache<T>, path: &Path, stamp: Stamp, val: T) {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(p, _, _)| p != path);
    while map.len() >= CACHE_CAP {
        map.remove(0);
    }
    map.push((path.to_path_buf(), stamp, val));
}

fn extend_held_record(
    path: &Path,
    stamp: Stamp,
    prev_end: u64,
    prev_probe: Vec<u8>,
    prev_rec: Arc<Record>,
) -> Result<Option<Arc<Record>>, ()> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|_| ())?;
    let fmeta = file.metadata().map_err(|_| ())?;
    if !fmeta.is_file()
        || (fmeta.dev(), fmeta.ino()) != (stamp.0, stamp.1)
        || fmeta.size() < prev_end
        || probe_file(&file, prev_end).ok().as_deref() != Some(prev_probe.as_slice())
    {
        return Ok(None);
    }
    let fstamp = stamp_of(&fmeta);
    let tail_len = (fmeta.size() - prev_end) as usize;
    if tail_len == 0 {
        if is_settled(&fmeta) {
            store_held(path, fstamp, prev_end, prev_probe, Arc::clone(&prev_rec));
        }
        return Ok(Some(prev_rec));
    }
    let tail = pread_exact_range(&file, prev_end, tail_len).map_err(|_| ())?;
    if tail.len() != tail_len {
        return Ok(None);
    }
    let mut next = (*prev_rec).clone();
    let tail_end = parse_lines(&tail, &mut next);
    let new_end = prev_end + tail_end as u64;
    let rec = Arc::new(next);
    if let Ok(new_probe) = probe_file(&file, new_end) {
        store_held(path, fstamp, new_end, new_probe, Arc::clone(&rec));
    }
    Ok(Some(rec))
}

/// The record at `path` as it stands now, parsed once per file version and extended incrementally on appends.
fn snapshot(path: &Path) -> Arc<Record> {
    // fail-open-allow: the render needs the opened version's stamp beside its bytes; unstated, every grant reads UNREADABLE
    let meta = match fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Arc::new(unreadable("the record did not read")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Arc::new(unreadable("no record yet")),
        Err(_) => return Arc::new(unreadable("the record did not read")),
    };
    let stamp = stamp_of(&meta);
    let settled = is_settled(&meta);
    let prev = {
        let mut map = held().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = map.iter().position(|h| h.path == path) {
            let exact = map[pos].stamp == stamp && settled;
            if exact {
                let rec = Arc::clone(&map[pos].rec);
                if pos + 1 < map.len() {
                    let hit = map.remove(pos);
                    map.push(hit);
                }
                return rec;
            }
            let h = &map[pos];
            (h.stamp.0 == stamp.0 && h.stamp.1 == stamp.1 && stamp.2 >= h.end && h.rec.why.is_none())
                .then(|| (h.end, h.probe.clone(), Arc::clone(&h.rec)))
        } else {
            None
        }
    };
    if let Some((prev_end, prev_probe, prev_rec)) = prev {
        match extend_held_record(path, stamp, prev_end, prev_probe, prev_rec) {
            Ok(Some(rec)) => return rec,
            Ok(None) => {}
            Err(()) => return Arc::new(unreadable("the record did not read")),
        }
    }
    let (rec, end, probe) = match read_regular(path) {
        Ok(bytes) => {
            let mut parsed = Record { ids: HashSet::new(), rows: HashMap::new(), why: None };
            let end = parse_lines(&bytes, &mut parsed);
            let probe = probe_slice(&bytes[..end]);
            (Arc::new(parsed), end as u64, probe)
        }
        Err(_) => (Arc::new(unreadable("the record did not read")), 0, Vec::new()),
    };
    if rec.why.is_none() || settled {
        store_held(path, stamp, end, probe, Arc::clone(&rec));
    }
    rec
}

fn store_held(path: &Path, stamp: Stamp, end: u64, probe: Vec<u8>, rec: Arc<Record>) {
    let mut map = held().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|h| h.path != path);
    while map.len() >= CACHE_CAP {
        map.remove(0);
    }
    map.push(HeldRecord { path: path.to_path_buf(), stamp, end, probe, rec });
}

fn unreadable(why: &'static str) -> Record {
    Record { ids: HashSet::new(), rows: HashMap::new(), why: Some(why) }
}

/// `Index._read`/`_add`: every first row by id; a line that does not parse, or holds no id or text, makes the whole
/// record corrupt (which is no card for any grant); a torn tail is an incomplete record, also no card.
fn parse_lines(bytes: &[u8], rec: &mut Record) -> usize {
    let end = bytes.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
    let incomplete = end < bytes.len();
    let mut corrupt = false;
    for line in bytes[..end].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let row = serde_json::from_slice::<Value>(line).ok().filter(Value::is_object);
        let (Some(id), Some(text)) = (
            row.as_ref().and_then(|r| r.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty()),
            row.as_ref().and_then(|r| r.get("text")).and_then(Value::as_str),
        ) else {
            corrupt = true;
            continue;
        };
        let (id, text) = (id.to_string(), text.to_string());
        if !rec.ids.insert(id.clone()) {
            continue;
        }
        rec.rows.insert(id, (text, row.unwrap_or(Value::Null)));
    }
    rec.why = if corrupt {
        Some("corrupt owner record")
    } else if incomplete {
        Some("incomplete owner record")
    } else {
        None
    };
    end
}

/// The rows a withdrawal stands on now (gen3 `ownerwords.Withdrawals`): the newest sidecar line per id decides.
struct Gone {
    ids: HashSet<String>,
    why: Option<&'static str>,
}

fn withdrawals(record: &Path) -> Arc<Gone> {
    static CACHE: OnceLock<SidecarCache<Gone>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let path = sidecar(record, ".withdrawn.jsonl");
    let (bytes, stamp, settled) = match read_sidecar_stamped(&path, cache) {
        Sidecar::Hit(hit) => return hit,
        Sidecar::Absent => return Arc::new(Gone { ids: HashSet::new(), why: None }),
        Sidecar::Err => return Arc::new(Gone { ids: HashSet::new(), why: Some("the withdrawal record did not read") }),
        Sidecar::Read(bytes, stamp, settled) => (bytes, stamp, settled),
    };
    let end = bytes.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
    let incomplete = end < bytes.len();
    let mut latest: HashMap<String, bool> = HashMap::new();
    let mut corrupt = false;
    for line in bytes[..end].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            corrupt = true;
            continue;
        };
        let (Some(id), Some(act)) = (v.get("id").and_then(Value::as_str), v.get("act").and_then(Value::as_str)) else {
            corrupt = true;
            continue;
        };
        match act {
            "withdraw" if !id.is_empty() => {
                latest.insert(id.to_string(), true);
            }
            "restore" if !id.is_empty() => {
                latest.insert(id.to_string(), false);
            }
            _ => corrupt = true,
        }
    }
    let out = Arc::new(Gone {
        ids: latest.into_iter().filter(|(_, gone)| *gone).map(|(id, _)| id).collect(),
        why: if corrupt {
            Some("corrupt withdrawal record")
        } else if incomplete {
            Some("incomplete withdrawal record")
        } else {
            None
        },
    });
    if settled {
        lru_put(cache, &path, stamp, Arc::clone(&out));
    }
    out
}

enum Sidecar<T> {
    Hit(Arc<T>),
    Absent,
    Err,
    Read(Vec<u8>, Stamp, bool),
}

/// A sidecar's bytes with stat-keyed settled caching: absent is no rows; unreadable is Err.
fn read_sidecar_stamped<T>(path: &Path, cache: &SidecarCache<T>) -> Sidecar<T> {
    // fail-open-allow: an absent sidecar is no withdrawals; an unreadable one is no card, reported by the caller
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Sidecar::Absent,
        Err(_) => Sidecar::Err,
        Ok(m) if !m.is_file() => Sidecar::Err,
        Ok(m) => {
            let stamp = stamp_of(&m);
            let settled = is_settled(&m);
            if settled {
                if let Some(hit) = lru_get(cache, path, stamp) {
                    return Sidecar::Hit(hit);
                }
            }
            match read_regular(path) {
                Ok(bytes) => Sidecar::Read(bytes, stamp, settled),
                Err(_) => Sidecar::Err,
            }
        }
    }
}

/// The session bindings the directives sidecar holds (gen3 `directives.Acts` `bound`/`read_complete`/`corrupt`).
struct Acts {
    bound: HashMap<String, HashSet<String>>,
    corrupt: bool,
    complete: bool,
}

fn acts(record: &Path) -> Arc<Acts> {
    static CACHE: OnceLock<SidecarCache<Acts>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let path = sidecar(record, ".directives.jsonl");
    let (bytes, stamp, settled) = match read_sidecar_stamped(&path, cache) {
        Sidecar::Hit(hit) => return hit,
        Sidecar::Absent => return Arc::new(Acts { bound: HashMap::new(), corrupt: false, complete: true }),
        Sidecar::Err => return Arc::new(Acts { bound: HashMap::new(), corrupt: false, complete: false }),
        Sidecar::Read(bytes, stamp, settled) => (bytes, stamp, settled),
    };
    let end = bytes.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
    let mut out = Acts { bound: HashMap::new(), corrupt: false, complete: end == bytes.len() };
    for line in bytes[..end].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Some(v) = serde_json::from_slice::<Value>(line).ok() else {
            out.corrupt = true;
            continue;
        };
        match v.get("act").and_then(Value::as_str).unwrap_or("") {
            "bind" => {
                let (Some(session), Some(seat)) = (
                    v.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    v.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()),
                ) else {
                    continue;
                };
                out.bound.entry(session.to_string()).or_default().insert(seat.to_string());
            }
            "slug" | "close" | "reopen" => {
                if v.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).is_none() {
                    out.corrupt = true;
                }
            }
            "relay" => {
                let named = ["source_id", "recipient", "by", "relay_row_id"]
                    .iter()
                    .all(|k| v.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
                if !named {
                    out.corrupt = true;
                }
            }
            _ => out.corrupt = true,
        }
    }
    let out = Arc::new(out);
    if settled {
        lru_put(cache, &path, stamp, Arc::clone(&out));
    }
    out
}

fn sidecar(record: &Path, suffix: &str) -> PathBuf {
    let s = record.to_string_lossy();
    let stem = s.strip_suffix(".jsonl").unwrap_or(&s);
    PathBuf::from(format!("{stem}{suffix}"))
}

/// The text this process first read for each (record path, id): a later read that differs is no grant (`CHANGED`).
/// The first text read per (record path, id), held for the process.
type Firsts = HashMap<(PathBuf, String), String>;

fn firsts() -> &'static Mutex<Firsts> {
    static FIRSTS: OnceLock<Mutex<Firsts>> = OnceLock::new();
    FIRSTS.get_or_init(Default::default)
}

/// `standinggrants.judge`: the grant that `ident` names now, or why it is not one.
fn judge(ident: &str, index: &Record, gone: &Gone, acts_cache: &mut Option<Arc<Acts>>, path: &Path) -> Result<Grant, &'static str> {
    if index.why.is_some() || gone.why.is_some() {
        return Err(UNREADABLE);
    }
    if !index.ids.contains(ident) {
        return Err(NOT_HIS);
    }
    if gone.ids.contains(ident) {
        return Err(WITHDRAWN);
    }
    let Some((text, row)) = index.rows.get(ident) else { return Err(NOT_HIS) };
    let first = firsts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((path.to_path_buf(), ident.to_string()))
        .or_insert_with(|| text.clone())
        .clone();
    if *text != first {
        return Err(CHANGED);
    }
    match recipient(row, acts_cache, path)? {
        Some(seat) => Ok(Grant {
            record: ident.to_string(),
            words: text.clone(),
            at: row.get("at").map_or_else(String::new, |v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }),
            seat,
        }),
        None => Err(NO_RECIPIENT),
    }
}

/// `standinggrants.recipient`: the row's own seat stamp, else the one seat its session is bound to; None for zero or
/// several. Err when the sidecar cannot establish a complete current binding set.
fn recipient(row: &Value, acts_cache: &mut Option<Arc<Acts>>, path: &Path) -> Result<Option<String>, &'static str> {
    if let Some(seat) = row.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Some(seat.to_string()));
    }
    let acts = acts_cache.get_or_insert_with(|| acts(path));
    if acts.corrupt || !acts.complete {
        return Err(UNREADABLE);
    }
    let Some(session) = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(acts.bound.get(session).filter(|seats| seats.len() == 1).and_then(|seats| seats.iter().next().cloned()))
}

/// A record's UTC stamp as the owner reads time: "2026-12-03 2:12pm PT". A stamp that does not parse is shown as it is.
pub fn pacific(at: &str) -> String {
    let parsed = UtcTimestamp::parse_rfc3339(at).or_else(|| UtcTimestamp::parse_iso_utc(at));
    match (parsed, zone()) {
        (Some(t), Some(zone)) => {
            let (seconds, _) = t.unix_parts();
            let local = seconds + zone.offset_at(seconds);
            let (y, m, d) = civil_from_days(local.div_euclid(86_400));
            let sod = local.rem_euclid(86_400);
            let (hour, minute) = (sod / 3600, sod / 60 % 60);
            format!(
                "{y:04}-{m:02}-{d:02} {}:{minute:02}{} PT",
                if hour % 12 == 0 { 12 } else { hour % 12 },
                if hour < 12 { "am" } else { "pm" }
            )
        }
        _ => format!("{} (UTC)", if at.is_empty() { "time UNKNOWN" } else { at }),
    }
}

fn zone() -> Option<&'static Zone> {
    static ZONE: OnceLock<Option<Zone>> = OnceLock::new();
    ZONE.get_or_init(|| Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").ok()).as_ref()
}

fn row_line(g: &Grant) -> String {
    format!("- \"{}\" (typed at {}, {}; record {})", g.words, g.seat, pacific(&g.at), g.record)
}

/// `standinggrants.render`: "" with no rows. A grant whose whole row does not fit inside `max_chars` is not shown and is
/// counted "too long for the card"; the title and the owner's-call line always stand.
fn render(rows: &[Grant], unshown: &BTreeMap<&'static str, usize>, max_chars: i64) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut tail = Vec::new();
    if !unshown.is_empty() {
        let counts: Vec<String> = unshown.iter().map(|(why, n)| format!("{n} {why}")).collect();
        tail.push(format!(
            "({} pinned grants did not verify against the owner record, so they are not shown: {}.)",
            unshown.values().sum::<usize>(),
            counts.join(", ")
        ));
    }
    tail.push(STILL_HIS.to_string());
    let text = |body: &[String], cut: usize| -> String {
        let mut lines = vec![TITLE.to_string()];
        lines.extend(body.iter().cloned());
        if cut > 0 {
            lines.push(format!(
                "({cut} grant(s) not shown: too long for the card's bound of {max_chars} characters; print them: {PRINT_ALL})"
            ));
        }
        lines.extend(tail.iter().cloned());
        lines.join("\n")
    };
    let mut body: Vec<String> = Vec::new();
    let mut cut = 0;
    for line in rows.iter().map(row_line) {
        let mut candidate = body.clone();
        candidate.push(line);
        // While fitting, the cut line is reserved for as many rows as are still unplaced (gen3 passes `len(rows)`).
        if text(&candidate, rows.len()).chars().count() as i64 <= max_chars {
            body = candidate;
        } else {
            cut += 1;
        }
    }
    text(&body, cut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scenario(n: usize) -> Option<(PathBuf, BTreeMap<String, Value>, Value)> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        // blackbox/ and export/manifest.json are both held out of the source export, so a missing
        // manifest marks the clean copy: there the recorded fixture skips by name, while the
        // development tree still fails on its absence.
        let fixture = root.join("blackbox/06-hooks-rulehost/gen3-hotfix-cf5730477f62-standing-grants-card.json");
        if !root.join("export/manifest.json").exists() && !fixture.exists() {
            eprintln!(
                "skipping: fixture {} absent under {}; run it in the development checkout",
                fixture.file_name().unwrap().to_string_lossy(),
                root.display()
            );
            return None;
        }
        let text = std::fs::read_to_string(&fixture).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        let sc = &doc["fixture"]["scenarios"][n];
        let dir = std::env::temp_dir().join(format!("g5-grants-unit-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        for (rel, body) in sc["steps"][0]["files"].as_object().unwrap() {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if let Some(text) = body.as_str() {
                std::fs::write(&path, text).unwrap();
            }
        }
        let settings: BTreeMap<String, Value> = serde_json::from_value(sc["steps"][0]["settings"].clone()).unwrap();
        Some((dir, settings, sc.clone()))
    }

    #[test]
    fn the_fixture_card_renders_byte_exact() {
        let Some((dir, settings, sc)) = scenario(0) else { return };
        let want = sc["steps"][0]["renders"]["fleet-codex"]["card"].as_str().unwrap();
        let got = card(&dir, &settings, Some("fleet-codex"));
        assert_eq!(got, want, "\nGOT {got:?}\nWANT {want:?}");
        assert_eq!(card(&dir, &settings, Some("other-seat")), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn standing_grants_caches_sidecars_and_incremental_record_appends() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "g5-grants-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let rec_path = state.join("owner-words.jsonl");
        let withdrawn_path = state.join("owner-words.withdrawn.jsonl");
        let directives_path = state.join("owner-words.directives.jsonl");

        let pad = "w".repeat(1600);
        {
            let mut f = std::fs::File::create(&rec_path).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"id": "grant-1", "text": "ship fast", "seat": "seat-a", "at": "2026-12-03T22:12:00Z"})
            )
            .unwrap();
            for i in 0..600usize {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({"id": format!("row-{i:04}"), "text": pad, "seat": "seat-other", "at": "2026-12-03T22:12:00Z"})
                )
                .unwrap();
            }
        }
        {
            let mut f = std::fs::File::create(&withdrawn_path).unwrap();
            let wpad = "x".repeat(350);
            for i in 0..600usize {
                writeln!(f, "{}", serde_json::json!({"id": format!("w-{i:04}"), "act": "withdraw", "pad": wpad})).unwrap();
            }
        }
        {
            let mut f = std::fs::File::create(&directives_path).unwrap();
            let dpad = "y".repeat(300);
            for i in 0..600usize {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({"act": "bind", "session": format!("sess-{i:04}"), "seat": "seat-other", "pad": dpad})
                )
                .unwrap();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2_100));

        let mut settings = BTreeMap::new();
        settings.insert(RECORDS_SETTING.into(), serde_json::json!(["grant-1"]));
        settings.insert("quote_check.record_file".into(), serde_json::json!(rec_path.to_string_lossy()));

        // Cold call warms caches and renders exact grant.
        let cold = card(&dir, &settings, Some("seat-a"));
        assert!(cold.contains("ship fast"), "expected grant-1: {cold}");

        // 10 warm calls must NOT re-read owner-words.jsonl, withdrawn, or directives sidecars.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let got = card(&dir, &settings, Some("seat-a"));
            assert_eq!(got, cold);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 4096,
            "10 warm standing_grants card() calls read {warm_rchar}B (expected < 4 KiB; uncached sidecars)"
        );

        // Appending 1 new owner-words row must incrementally read only the appended bytes, NOT all ~1 MiB.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&rec_path)
            .unwrap()
            .write_all(b"{\"id\":\"grant-2\",\"text\":\"keep green\",\"seat\":\"seat-a\",\"at\":\"2026-12-03T22:15:00Z\"}\n")
            .unwrap();
        settings.insert(RECORDS_SETTING.into(), serde_json::json!(["grant-1", "grant-2"]));
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after_append = card(&dir, &settings, Some("seat-a"));
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(after_append.contains("keep green"), "must see newly appended grant-2: {after_append}");
        assert!(
            inc_rchar < 16_384,
            "incremental append to owner-words.jsonl read {inc_rchar}B (expected < 16 KiB)"
        );

        // Appending a withdrawal must invalidate the withdrawn cache immediately.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&withdrawn_path)
            .unwrap()
            .write_all(b"{\"id\":\"grant-2\",\"act\":\"withdraw\"}\n")
            .unwrap();
        let after_withdraw = card(&dir, &settings, Some("seat-a"));
        assert!(!after_withdraw.contains("keep green"), "withdrawn grant-2 must disappear: {after_withdraw}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn torn_withdrawal_sidecar_fails_closed_and_hides_grant() {
        static W3_SEQ: AtomicU64 = AtomicU64::new(1);
        let n = W3_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-grants-w3-torn-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        fs::create_dir_all(&state).unwrap();
        let rec_path = state.join("owner-words.jsonl");
        let withdrawn_path = state.join("owner-words.withdrawn.jsonl");

        let rec_line = serde_json::json!({
            "id": "grant-torn-1",
            "text": "ship safely",
            "seat": "seat-a",
            "at": "2026-12-03T22:12:00Z"
        })
        .to_string();
        fs::write(&rec_path, format!("{rec_line}\n")).unwrap();

        // Torn withdrawal line missing trailing newline must fail closed, never honor the revoked grant.
        let torn_withdraw = serde_json::json!({"id": "grant-torn-1", "act": "withdraw"}).to_string();
        fs::write(&withdrawn_path, torn_withdraw).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert(RECORDS_SETTING.into(), serde_json::json!(["grant-torn-1"]));
        settings.insert(
            "quote_check.record_file".into(),
            serde_json::json!(rec_path.to_string_lossy()),
        );

        let rendered = card(&dir, &settings, Some("seat-a"));
        let _ = fs::remove_dir_all(&dir);
        assert!(
            rendered.is_empty(),
            "torn withdrawal sidecar must fail closed and suppress card, got: {rendered}"
        );
    }
}
