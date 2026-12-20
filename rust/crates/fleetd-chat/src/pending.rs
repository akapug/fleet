
use crate::address;
use crate::names::{canonical, clip, recipient_matches, seat_label};
use crate::render::{ack_ids, launder, truthy, Row};
use crate::roster;
use crate::settings::Settings;
use crate::store::{seat_key, slug, ChatStore};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The ask-close notice's sender (machine.py ASK_CLOSE).
pub const ASK_CLOSE: &str = "ask-close";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fault {
    pub kind: String,
    pub r#where: String,
    pub reason: String,
}

fn fault(kind: &str, w: &str, reason: &str) -> Fault {
    Fault { kind: kind.into(), r#where: w.into(), reason: reason.into() }
}

pub(crate) type Place = (String, u64, u64);

/// One row still owed an answer (owedindex.Owe).
pub struct Owe {
    pub room: String,
    pub dev: u64,
    pub ino: u64,
    pub end: u64,
    pub rid: String,
    pub frm: String,
    pub to: BTreeSet<String>,
    pub row: Row,
}

pub(crate) fn fold(name: &str) -> String {
    name.trim().trim_start_matches('@').to_lowercase()
}

fn text_of(row: &Row) -> &str {
    row.get("text").and_then(Value::as_str).unwrap_or("")
}

fn get<'a>(row: &'a Row, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn epoch(ts: Option<&Value>) -> Option<i64> {
    ts.and_then(Value::as_str).and_then(fleetd_infra::time::strict_ts_epoch).map(|e| e as i64)
}

/// classify.commit_key: the server's commit stamp, else the start of the ts second, in ns.
pub(crate) fn commit_key(row: &Row) -> Option<i128> {
    if let Some(at) = row.get("ksig").and_then(|k| k.get("at")).and_then(Value::as_i64).filter(|a| *a > 0) {
        return Some(at as i128);
    }
    epoch(row.get("ts")).map(|e| e as i128 * 1_000_000_000)
}

/// A missing stamp is legacy name-based settlement. An empty stamp is positive
/// evidence that this post answers no shown asks. Both replay paths use this rule.
pub(crate) fn exact_answers(ids: &mut BTreeSet<String>, shown: Option<&Value>) -> bool {
    let Some(shown) = shown else { return false };
    if !ids.is_empty() { return true; }
    if let Some(rows) = shown.as_array() {
        ids.extend(rows.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned));
    }
    true
}

/// classify.answer_of: (row ids it answers, folded names it answers).
pub(crate) fn answer_of(row: &Row) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut ids: BTreeSet<String> = ack_ids(row).into_iter().collect();
    ids.extend(crate::tags::answer_ids(row.get("tagged")));
    if let Some(reply) = row.get("reply_to").filter(|v| truthy(Some(v))) {
        ids.insert(crate::render::py_str(reply));
        return (ids, BTreeSet::new());
    }
    let shown = match row.get("ksig") {
        Some(sig) => sig.get("shown_answers"),
        None => row.get("shown_answers"),
    };
    if exact_answers(&mut ids, shown) { return (ids, BTreeSet::new()); }
    let text = text_of(row);
    let mut named = BTreeSet::new();
    if text.contains('@') {
        let clean: Vec<char> = address::strip_code_spans(text).chars().collect();
        let mut i = 0;
        while i < clean.len() {
            if clean[i] == '@' {
                let mut j = i + 1;
                while j < clean.len() && (clean[j].is_ascii_alphanumeric() || "._/-".contains(clean[j])) {
                    j += 1;
                }
                if j > i + 1 {
                    named.insert(fold(&clean[i + 1..j].iter().collect::<String>()));
                }
                i = j.max(i + 1);
            } else {
                i += 1;
            }
        }
    }
    for k in ["dm", "rfrom"] {
        if let Some(v) = row.get(k).filter(|v| truthy(Some(v))) {
            named.insert(fold(&crate::render::py_str(v)));
        }
    }
    named.remove("");
    (ids, named)
}

/// Where each seat last named each sender: (the end offset in that file, its commit key).
pub(crate) type Naming = BTreeMap<Place, (u64, Option<i128>)>;

/// `classify.Said`: who answered what (shared by `pending` and `owedasks`).
#[derive(Default)]
pub(crate) struct Said {
    pub(crate) ids: BTreeMap<(String, String), Option<i128>>,
    pub(crate) named: BTreeMap<(String, String), Naming>,
}

fn later(a: Option<i128>, b: Option<i128>) -> Option<i128> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(x), Some(y)) => Some(x.max(y)),
    }
}

impl Said {
    pub(crate) fn add_parts(
        &mut self,
        who: &str,
        ids: &BTreeSet<String>,
        named: &BTreeSet<String>,
        key: Option<i128>,
        place: &Place,
        end: u64,
    ) {
        if who.is_empty() || (ids.is_empty() && named.is_empty()) {
            return;
        }
        for i in ids {
            let k = (who.to_string(), i.clone());
            let prev = self.ids.get(&k).copied().flatten();
            self.ids.insert(k, later(key, prev));
        }
        for n in named {
            let said = self.named.entry((who.to_string(), n.clone())).or_default();
            let next = match said.get(place) {
                Some((e, k)) => (end.max(*e), later(key, *k)),
                None => (end, key),
            };
            said.insert(place.clone(), next);
        }
    }

    pub(crate) fn add(&mut self, row: &Row, place: &Place, end: u64) {
        let (ids, named) = answer_of(row);
        if ids.is_empty() && named.is_empty() {
            return;
        }
        let who = fold(get(row, "from"));
        self.add_parts(&who, &ids, &named, commit_key(row), place, end);
    }

    pub(crate) fn answered(&self, who: &str, rid: &str, sender: &str, place: &Place, end: u64, key: Option<i128>) -> bool {
        if self.ids.contains_key(&(who.to_string(), rid.to_string())) {
            return true;
        }
        self.named.get(&(who.to_string(), sender.to_string())).is_some_and(|said| {
            said.iter().any(|(w, (last_end, last_key))| {
                if w == place {
                    *last_end > end
                } else {
                    matches!((key, last_key), (Some(k), Some(l)) if l > &k)
                }
            })
        })
    }
}

/// ack.py `_foreign_addressees`: the row directly asks someone and none of them is one of `names`. ack refuses such a row as
/// another seat's, and the Stop guard (stopread `holds`) holds by this same test, so a row no ack could clear never holds.
pub fn foreign(recips: &[(String, String)], names: &[String]) -> bool {
    !recips.is_empty() && !recips.iter().any(|(c, _)| names.iter().any(|n| recipient_matches(c, n)))
}

/// pendingview._recipients: (canonical, shown) of each seat a row directly asks. `keys` maps a canonical name to its roster
/// key; `unresolved` keeps a mention no roster row answers (the sender's view only).
pub fn recipients(m: &Row, keys: &BTreeMap<String, String>, unresolved: bool) -> Vec<(String, String)> {
    if truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient")) {
        return Vec::new();
    }
    if let Some(dm) = m.get("dm").filter(|v| truthy(Some(v))) {
        let dm = crate::render::py_str(dm);
        let shown = m.get("dm_display").filter(|v| truthy(Some(v))).map(crate::render::py_str).unwrap_or_else(|| dm.clone());
        return match canonical(&dm) {
            Some(c) => {
                let shown = if crate::names::is_seat_token(shown.trim().trim_start_matches('@')) { shown.trim().trim_start_matches('@').to_string() } else { dm.trim().trim_start_matches('@').to_string() };
                vec![(c, shown)]
            }
            None if unresolved => vec![(shown.clone(), shown)],
            None => Vec::new(),
        };
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let clean: Vec<char> = address::strip_code_spans(text_of(m)).chars().collect();
    let edge = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let mut i = 0;
    while i < clean.len() {
        if clean[i] == '@' && (i == 0 || !edge(clean[i - 1])) {
            let mut j = i + 1;
            while j < clean.len() && j - i <= 64 && edge(clean[j]) {
                j += 1;
            }
            if j > i + 1 {
                let tok: String = clean[i + 1..j].iter().collect();
                let tok = tok.trim_end_matches('.').to_string();
                i = j;
                if tok.is_empty() || address::broadcast_token(&format!("@{tok}")) {
                    continue;
                }
                let cf = canonical(&tok);
                let k = cf.as_ref().and_then(|c| keys.get(c).cloned());
                let k = match (k, &cf) {
                    (Some(k), _) => Some(k),
                    (None, Some(c)) if unresolved && !c.is_empty() => Some(tok.clone()),
                    _ => None,
                };
                let cfs = cf.clone().unwrap_or_default();
                if let Some(k) = k {
                    if seen.insert(cfs.clone()) {
                        out.push((cfs, k));
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    if let Some(rf) = m.get("rfrom").and_then(Value::as_str).and_then(canonical) {
        if !seen.contains(&rf) {
            let k = keys.get(&rf).cloned().or_else(|| unresolved.then(|| m.get("rfrom").map(crate::render::py_str).unwrap_or_default().trim().trim_start_matches('@').to_string()));
            if let Some(k) = k {
                out.push((rf, k));
            }
        }
    }
    out
}

/// pendingview._roster_keys.
pub(crate) fn roster_keys(rows: &Map<String, Value>) -> BTreeMap<String, String> {
    rows.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect()
}

/// One ack line as read.py ack_acts reads it: the act it records, a line it skips, or a torn line that hides them all.
enum AckLine {
    Act(Row),
    Skip,
    Torn,
}

fn ack_line(line: &[u8]) -> AckLine {
    let Ok(Value::Object(r)) = std::str::from_utf8(line).map_err(|_| ()).and_then(|s| serde_json::from_str::<Value>(s).map_err(|_| ())) else {
        if std::str::from_utf8(line).ok().and_then(|s| serde_json::from_str::<Value>(s).ok()).is_none() {
            return AckLine::Torn;
        }
        return AckLine::Skip;
    };
    let key = match r.get("row").and_then(Value::as_str) {
        Some(k) => k.to_string(),
        None => match (r.get("state").and_then(Value::as_str), r.get("id").and_then(Value::as_str), r.get("seat").and_then(Value::as_str)) {
            (Some("withdrawn"), Some(id), Some(seat)) if !id.is_empty() && !seat.is_empty() => id.to_string(),
            _ => return AckLine::Skip,
        },
    };
    let ids: Vec<Value> = match r.get("rows") {
        Some(v) if truthy(Some(v)) => match v.as_array() {
            Some(a) => a.clone(),
            None => return AckLine::Skip,
        },
        _ => vec![json!(key)],
    };
    let mut act = Map::new();
    act.insert("from".into(), r.get("seat").cloned().unwrap_or(Value::Null));
    act.insert("ack".into(), ids[0].clone());
    act.insert("ackstate".into(), r.get("state").cloned().unwrap_or(Value::Null));
    act.insert("ts".into(), r.get("ts").cloned().unwrap_or(Value::Null));
    if ids.len() > 1 {
        act.insert("acks".into(), Value::Array(ids));
    }
    if let Some(s) = r.get("session").filter(|v| truthy(Some(v))) {
        act.insert("session".into(), s.clone());
    }
    act.insert("text".into(), json!(r.get("note").and_then(Value::as_str).unwrap_or("")));
    if let Some(ev) = r.get("evidence").filter(|v| v.is_object()) {
        act.insert("evidence".into(), ev.clone());
    }
    AckLine::Act(act)
}

/// `{row id: {canonical seat or "withdrawn:<seat>"}}` derived incrementally from a room's ack records.
pub type AckMap = BTreeMap<String, BTreeSet<Option<String>>>;

/// `{sid8: [indices into acts]}` of non-withdrawn session-bound ack records, so `ChatRooms::recorded` scans only
/// one session's acks instead of the room's whole ack history.
pub type AckSessionMap = HashMap<String, Vec<u32>>;

const ACK_RACY_NS: i64 = 2_000_000_000;

fn fold_ack_act(map: &mut AckMap, act: &Row) {
    let who = act.get("from").and_then(Value::as_str).and_then(canonical);
    let token = if act.get("ackstate").and_then(Value::as_str) == Some("withdrawn") {
        Some(format!("withdrawn:{}", who.as_deref().unwrap_or("None")))
    } else {
        who
    };
    for id in ack_ids(act) {
        map.entry(id).or_default().insert(token.clone());
    }
}

fn fold_ack_session(by_session: &mut AckSessionMap, act: &Row, idx: usize) {
    if act.get("ackstate").and_then(Value::as_str) == Some("withdrawn") {
        return;
    }
    if let Some(sid) = act.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if let Ok(i) = u32::try_from(idx) {
            by_session.entry(sid.to_owned()).or_default().push(i);
        }
    }
}

fn meta_times_ns(meta: &std::fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), meta.ctime() * 1_000_000_000 + meta.ctime_nsec())
}

pub(crate) fn settled_regular_stamp(meta: &std::fs::Metadata) -> Option<crate::statkey::Stamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    use std::os::unix::fs::MetadataExt;
    let (mtime_ns, ctime_ns) = meta_times_ns(meta);
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(ACK_RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

const DEFAULT_ACK_TAILS_MAX: usize = 512;
const DEFAULT_ACK_TAILS_HOLD_BYTES: u64 = 33_554_432;
/// Idle TTL for cached room ack tails: cold/historical rooms untouched for 10 minutes are reaped
/// in O(expired) from the front of the LRU on cache touches/inserts and during non-blocking census.
const ACK_TAILS_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
/// Per-entry fixed overhead in `AckTailCache`'s `Lru` (`map` + `order` nodes) so `total_bytes`
/// faithfully reflects cache metadata and `census` bytes stay strictly `<= bound_bytes`.
const ACK_TAIL_SLOT_OVERHEAD_BYTES: u64 = 192;

static ACK_TAILS_MAX: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(DEFAULT_ACK_TAILS_MAX);
static ACK_TAILS_HOLD_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(DEFAULT_ACK_TAILS_HOLD_BYTES);

/// One room's ack records read so far: immutable `Arc`-shared snapshot so concurrent readers never evict each other
/// from `TAILS` and steady-state reads neither open the file nor clone thousands of rows or rebuild `AckMap`.
///
/// `by_row` is populated lazily on first `ack_map_shared` demand (and incrementally folded on subsequent appends once
/// present), saving ~37% heap on rooms only queried via `ack_acts` / `ack_acts_by_session`.
struct AckSnap {
    dev: u64,
    ino: u64,
    off: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled: Option<crate::statkey::Stamp>,
    acts: Arc<Vec<Row>>,
    acts_heap: u64,
    by_row: Option<Arc<AckMap>>,
    by_row_heap: u64,
    by_session: Arc<AckSessionMap>,
    heap_bytes: u64,
    torn: bool,
}

struct AckTailEntry {
    snap: Arc<AckSnap>,
    accounted_bytes: u64,
    last_access: std::time::Instant,
}

#[derive(Default)]
struct AckTailCache {
    lru: crate::statkey::Lru<std::path::PathBuf, AckTailEntry>,
    total_bytes: u64,
}

impl AckTailCache {
    fn evict_expired(&mut self, now: std::time::Instant, ttl: std::time::Duration) {
        while let Some((_, entry)) = self.lru.peek_oldest() {
            if now.saturating_duration_since(entry.last_access) < ttl {
                break;
            }
            if let Some((_, gone)) = self.lru.pop_oldest() {
                self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
            }
        }
    }

    fn evict_to_limits(&mut self, max_files: usize, max_bytes: u64) {
        while self.lru.len() > max_files || self.total_bytes > max_bytes {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn remove(&mut self, path: &std::path::Path) {
        if let Some(gone) = self.lru.remove_val(path) {
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn get_fresh(
        &mut self,
        path: &std::path::Path,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) -> Option<Arc<AckSnap>> {
        self.evict_expired(now, ttl);
        self.evict_to_limits(max_files, max_bytes);
        let entry = self.lru.get_mut(path)?;
        entry.last_access = now;
        Some(Arc::clone(&entry.snap))
    }

    fn insert(
        &mut self,
        path: std::path::PathBuf,
        snap: Arc<AckSnap>,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) {
        self.evict_expired(now, ttl);
        let supersede = self.lru.peek(&path).is_some_and(|cur| {
            let c = &cur.snap;
            (c.dev, c.ino) == (snap.dev, snap.ino)
                && (c.mtime_ns, c.ctime_ns) >= (snap.mtime_ns, snap.ctime_ns)
                && (c.off > snap.off
                    || (c.off == snap.off && c.by_row.is_some() && snap.by_row.is_none()))
        });
        if supersede {
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        let accounted_bytes = snap
            .heap_bytes
            .saturating_add(path.capacity() as u64)
            .saturating_add(ACK_TAIL_SLOT_OVERHEAD_BYTES);
        // Oversized single room (or budget == 0): return full parse to caller without caching
        // and without evicting other hot rooms.
        if max_bytes == 0 || accounted_bytes > max_bytes {
            self.remove(&path);
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        self.remove(&path);
        let target_files = max_files.max(1);
        while self.lru.len() >= target_files
            || self.total_bytes.saturating_add(accounted_bytes) > max_bytes
        {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
        self.lru.insert(
            path,
            AckTailEntry { snap, accounted_bytes, last_access: now },
            target_files,
        );
        self.total_bytes = self.total_bytes.saturating_add(accounted_bytes);
    }
}

type AckTails = std::sync::Mutex<AckTailCache>;

/// Each room's ack records as read so far, by its ack file: bounded by both `chat.ack_tails_max` files
/// and `chat.ack_tails_hold_bytes` heap bytes (LRU eviction) plus a 10-minute idle TTL.
static TAILS: std::sync::OnceLock<AckTails> = std::sync::OnceLock::new();

fn exact_btree_bytes(len: usize, slot: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let nodes = len.div_ceil(7);
    let per_node = slot
        .saturating_mul(11)
        .saturating_add(12 * std::mem::size_of::<usize>() + 16);
    nodes.saturating_mul(per_node)
}

fn exact_row_heap(row: &Row) -> u64 {
    let bytes = fleetd_infra::heap::bytes_of(row);
    let _ = fleetd_infra::heap::take_sampled();
    bytes
}

fn exact_ack_map_bytes(map: &AckMap) -> u64 {
    let mut total = exact_btree_bytes(
        map.len(),
        std::mem::size_of::<(String, BTreeSet<Option<String>>)>(),
    );
    for (k, set) in map {
        total = total
            .saturating_add(k.capacity())
            .saturating_add(exact_btree_bytes(set.len(), std::mem::size_of::<Option<String>>()));
        for s in set.iter().flatten() {
            total = total.saturating_add(s.capacity());
        }
    }
    total.saturating_add(2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckMap>()) as u64
}

fn exact_session_map_bytes(map: &AckSessionMap) -> u64 {
    let cap = map.capacity();
    let table = if cap == 0 {
        0
    } else {
        let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
        let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
        buckets.saturating_mul(std::mem::size_of::<(String, Vec<u32>)>().saturating_add(1))
    };
    let mut total = table;
    for (k, v) in map {
        total = total
            .saturating_add(k.capacity())
            .saturating_add(v.capacity().saturating_mul(std::mem::size_of::<u32>()));
    }
    total.saturating_add(2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckSessionMap>()) as u64
}

fn compute_snap_heap_bytes(
    acts: &Vec<Row>,
    acts_heap: u64,
    by_row_heap: u64,
    by_session: &AckSessionMap,
) -> u64 {
    let arc_snap = (2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckSnap>()) as u64;
    let acts_vec = (2 * std::mem::size_of::<usize>()
        + std::mem::size_of::<Vec<Row>>()
        + acts.capacity().saturating_mul(std::mem::size_of::<Row>())) as u64;
    arc_snap
        .saturating_add(acts_vec)
        .saturating_add(acts_heap)
        .saturating_add(by_row_heap)
        .saturating_add(exact_session_map_bytes(by_session))
}

fn build_ack_map(acts: &[Row]) -> AckMap {
    let mut map = AckMap::new();
    for act in acts {
        fold_ack_act(&mut map, act);
    }
    map
}

fn ack_tail_limits(store: &ChatStore, publish_globals: bool) -> (usize, u64) {
    let settings = store.settings();
    let max_files = settings.usize("chat.ack_tails_max").max(1);
    let max_bytes = settings.usize("chat.ack_tails_hold_bytes") as u64;
    if publish_globals {
        ACK_TAILS_MAX.store(max_files, std::sync::atomic::Ordering::Relaxed);
        ACK_TAILS_HOLD_BYTES.store(max_bytes, std::sync::atomic::Ordering::Relaxed);
    }
    (max_files, max_bytes)
}

impl fleetd_infra::heap::HeapSize for Said {
    fn heap_bytes(&self) -> usize {
        let named: usize = self
            .named
            .iter()
            .map(|(k, v)| fleetd_infra::heap::HeapSize::heap_bytes(k) + v.len() * std::mem::size_of::<(Place, (u64, Option<i128>))>() * 3 / 2)
            .sum();
        fleetd_infra::heap::HeapSize::heap_bytes(&self.ids) + named
    }
}

fn census_in(tails: &AckTails, max_files: usize, max_bytes: u64) -> fleetd_infra::heap::Reading {
    let reading = fleetd_infra::heap::Reading::new(
        "chat.pending.ack_tails",
        "pending.rs:TAILS",
        "chat.ack_tails_max files / chat.ack_tails_hold_bytes LRU + 10m idle TTL",
    )
    .bound(max_files)
    .bound_bytes(max_bytes);
    match fleetd_infra::heap::peek(tails) {
        Ok(mut held) => {
            held.evict_expired(std::time::Instant::now(), ACK_TAILS_IDLE_TTL);
            held.evict_to_limits(max_files, max_bytes);
            reading.entries(held.lru.len()).bytes(held.total_bytes)
        }
        Err(why) => reading.skipped(why),
    }
}

/// The ack tails: rooms whose ack records are held parsed, bounded by `chat.ack_tails_max` files,
/// `chat.ack_tails_hold_bytes` heap bytes (LRU), and a 10-minute idle TTL swept non-blockingly here.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(tails) = TAILS.get() else { return Vec::new() };
    let max_files = ACK_TAILS_MAX.load(std::sync::atomic::Ordering::Relaxed);
    let max_bytes = ACK_TAILS_HOLD_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    vec![census_in(tails, max_files, max_bytes)]
}

fn empty_acts() -> Arc<Vec<Row>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<Row>>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn empty_ack_map() -> Arc<AckMap> {
    static EMPTY: std::sync::OnceLock<Arc<AckMap>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AckMap::new())))
}

fn empty_session_map() -> Arc<AckSessionMap> {
    static EMPTY: std::sync::OnceLock<Arc<AckSessionMap>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AckSessionMap::new())))
}

fn evict_ack_snap(tails: &AckTails, path: &std::path::Path) {
    if let Ok(mut held) = tails.lock() {
        held.remove(path);
    }
}

fn store_ack_snap(
    tails: &AckTails,
    path: std::path::PathBuf,
    snap: Arc<AckSnap>,
    max_files: usize,
    max_bytes: u64,
) {
    if let Ok(mut held) = tails.lock() {
        held.insert(path, snap, std::time::Instant::now(), max_files, max_bytes, ACK_TAILS_IDLE_TTL);
    }
}

fn ensure_snap_map(
    tails: &AckTails,
    path: std::path::PathBuf,
    snap: &AckSnap,
    settled_override: Option<Option<crate::statkey::Stamp>>,
    times: (i64, i64),
    limits: (usize, u64),
) -> Arc<AckMap> {
    let (mtime_ns, ctime_ns) = times;
    let (max_files, max_bytes) = limits;
    if let Some(ref existing) = snap.by_row {
        if let Some(new_settled) = settled_override {
            let promoted = Arc::new(AckSnap {
                dev: snap.dev,
                ino: snap.ino,
                off: snap.off,
                mtime_ns,
                ctime_ns,
                settled: new_settled,
                acts: Arc::clone(&snap.acts),
                acts_heap: snap.acts_heap,
                by_row: Some(Arc::clone(existing)),
                by_row_heap: snap.by_row_heap,
                by_session: Arc::clone(&snap.by_session),
                heap_bytes: snap.heap_bytes,
                torn: snap.torn,
            });
            store_ack_snap(tails, path, promoted, max_files, max_bytes);
        }
        return Arc::clone(existing);
    }
    let map = build_ack_map(&snap.acts);
    let by_row_heap = exact_ack_map_bytes(&map);
    let map_arc = Arc::new(map);
    let heap_bytes = compute_snap_heap_bytes(&snap.acts, snap.acts_heap, by_row_heap, &snap.by_session);
    let upgraded = Arc::new(AckSnap {
        dev: snap.dev,
        ino: snap.ino,
        off: snap.off,
        mtime_ns,
        ctime_ns,
        settled: settled_override.unwrap_or(snap.settled),
        acts: Arc::clone(&snap.acts),
        acts_heap: snap.acts_heap,
        by_row: Some(Arc::clone(&map_arc)),
        by_row_heap,
        by_session: Arc::clone(&snap.by_session),
        heap_bytes,
        torn: snap.torn,
    });
    store_ack_snap(tails, path, upgraded, max_files, max_bytes);
    map_arc
}

fn ack_state(
    store: &ChatStore,
    room: &str,
    need_map: bool,
) -> (Arc<Vec<Row>>, Arc<AckMap>, Arc<AckSessionMap>, Option<String>) {
    let tails = TAILS.get_or_init(Default::default);
    ack_state_in(tails, store, room, need_map, true)
}

fn ack_state_in(
    tails: &AckTails,
    store: &ChatStore,
    room: &str,
    need_map: bool,
    publish_globals: bool,
) -> (Arc<Vec<Row>>, Arc<AckMap>, Arc<AckSessionMap>, Option<String>) {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let path = store.ack_path(room);
    let (max_files, max_bytes) = ack_tail_limits(store, publish_globals);
    let now = std::time::Instant::now();
    let unreadable = |e: std::io::Error| {
        (empty_acts(), empty_ack_map(), empty_session_map(), Some(format!("ack state unreadable ({})", crate::readop::py_exc_name(&e))))
    };
    let not_regular = || (empty_acts(), empty_ack_map(), empty_session_map(), Some("ack state unreadable (OSError)".into()));
    let torn_err = || (empty_acts(), empty_ack_map(), empty_session_map(), Some("torn ack state".into()));

    // Fast path: stat without removing from TAILS. Settled & unchanged files answer with zero open/read/clone.
    let pre_meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_snap(tails, &path);
            return (empty_acts(), empty_ack_map(), empty_session_map(), None);
        }
        Err(e) => return unreadable(e),
    };
    let held = tails.lock().ok().and_then(|mut t| {
        t.get_fresh(&path, now, max_files, max_bytes, ACK_TAILS_IDLE_TTL)
    });
    if pre_meta.file_type().is_file() {
        if let Some(stamp) = settled_regular_stamp(&pre_meta) {
            if let Some(ref snap) = held {
                if snap.settled == Some(stamp) {
                    if snap.torn {
                        return torn_err();
                    }
                    let map_arc = if need_map {
                        ensure_snap_map(tails, path, snap, None, (snap.mtime_ns, snap.ctime_ns), (max_files, max_bytes))
                    } else {
                        snap.by_row.as_ref().map_or_else(empty_ack_map, Arc::clone)
                    };
                    return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
                }
            }
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_snap(tails, &path);
            return (empty_acts(), empty_ack_map(), empty_session_map(), None);
        }
        Err(e) => return unreadable(e),
    };
    let meta = match fh.metadata() {
        Ok(m) => m,
        Err(e) => return unreadable(e),
    };
    if !meta.file_type().is_file() && !meta.is_dir() {
        return not_regular();
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.size());
    let (mtime_ns, ctime_ns) = meta_times_ns(&meta);
    let settled_now = settled_regular_stamp(&meta);

    let mut resumed = held.filter(|t| {
        (t.dev, t.ino) == (dev, ino)
            && t.off <= size
            && (t.off < size || (t.mtime_ns, t.ctime_ns) == (mtime_ns, ctime_ns))
    });
    let mut data = Vec::new();
    let mut read_from = |at: u64, buf: &mut Vec<u8>| {
        buf.clear();
        fh.seek(SeekFrom::Start(at)).and_then(|_| fh.read_to_end(buf))
    };
    let mut base_off = resumed.as_ref().map_or(0, |t| t.off);
    let mut read = read_from(base_off.saturating_sub(1), &mut data);
    let mut slice_start = 0usize;
    if base_off > 0 && read.is_ok() {
        if data.first() == Some(&b'\n') {
            slice_start = 1;
        } else {
            resumed = None;
            base_off = 0;
            slice_start = 0;
            read = read_from(0, &mut data);
        }
    }
    if let Err(e) = read {
        return unreadable(e);
    }
    let slice = &data[slice_start..];

    // Steady-state racy or first settled check with no new bytes: reuse Arcs without cloning rows or rebuilding map.
    if slice.is_empty() {
        if let Some(snap) = resumed {
            let promote = (settled_now.is_some() && snap.settled != settled_now && snap.off == size)
                .then_some(settled_now);
            if snap.torn {
                if let Some(new_settled) = promote {
                    let promoted = Arc::new(AckSnap {
                        dev,
                        ino,
                        off: snap.off,
                        mtime_ns,
                        ctime_ns,
                        settled: new_settled,
                        acts: Arc::clone(&snap.acts),
                        acts_heap: snap.acts_heap,
                        by_row: snap.by_row.as_ref().map(Arc::clone),
                        by_row_heap: snap.by_row_heap,
                        by_session: Arc::clone(&snap.by_session),
                        heap_bytes: snap.heap_bytes,
                        torn: snap.torn,
                    });
                    store_ack_snap(tails, path, promoted, max_files, max_bytes);
                }
                return torn_err();
            }
            if need_map {
                let map_arc = ensure_snap_map(tails, path, &snap, promote, (mtime_ns, ctime_ns), (max_files, max_bytes));
                return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
            }
            if let Some(new_settled) = promote {
                let promoted = Arc::new(AckSnap {
                    dev,
                    ino,
                    off: snap.off,
                    mtime_ns,
                    ctime_ns,
                    settled: new_settled,
                    acts: Arc::clone(&snap.acts),
                    acts_heap: snap.acts_heap,
                    by_row: snap.by_row.as_ref().map(Arc::clone),
                    by_row_heap: snap.by_row_heap,
                    by_session: Arc::clone(&snap.by_session),
                    heap_bytes: snap.heap_bytes,
                    torn: snap.torn,
                });
                store_ack_snap(tails, path, promoted, max_files, max_bytes);
            }
            let map_arc = snap.by_row.as_ref().map_or_else(empty_ack_map, Arc::clone);
            return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
        }
    }

    let whole = slice.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    let want_map = need_map || resumed.as_ref().is_some_and(|s| s.by_row.is_some());
    let (acts_arc, acts_heap, map_opt, by_row_heap, sess_arc, torn) = if whole > 0 {
        let mut parsed_new: Vec<Row> = Vec::new();
        let mut torn = resumed.as_ref().is_some_and(|s| s.torn);
        for line in slice[..whole].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            match ack_line(line) {
                _ if torn => break,
                AckLine::Act(act) => parsed_new.push(act),
                AckLine::Skip => {}
                AckLine::Torn => torn = true,
            }
        }
        if parsed_new.is_empty() && !torn {
            if let Some(snap) = &resumed {
                let (map_opt, by_row_heap) = if want_map && snap.by_row.is_none() {
                    let m = build_ack_map(&snap.acts);
                    let b = exact_ack_map_bytes(&m);
                    (Some(Arc::new(m)), b)
                } else {
                    (snap.by_row.as_ref().map(Arc::clone), snap.by_row_heap)
                };
                (Arc::clone(&snap.acts), snap.acts_heap, map_opt, by_row_heap, Arc::clone(&snap.by_session), false)
            } else {
                let (map_opt, by_row_heap) = if want_map {
                    let m = empty_ack_map();
                    let b = exact_ack_map_bytes(&m);
                    (Some(m), b)
                } else {
                    (None, 0)
                };
                (empty_acts(), 0, map_opt, by_row_heap, empty_session_map(), false)
            }
        } else {
            let base_len = resumed.as_ref().map_or(0, |s| s.acts.len());
            let mut acts = Vec::with_capacity(base_len.saturating_add(parsed_new.len()));
            if let Some(snap) = &resumed {
                acts.extend(snap.acts.iter().cloned());
            }
            let mut acts_heap = resumed.as_ref().map_or(0, |s| s.acts_heap);
            let mut by_row = if want_map {
                Some(match resumed.as_ref().and_then(|s| s.by_row.as_ref()) {
                    Some(prev) => (**prev).clone(),
                    None => build_ack_map(&acts),
                })
            } else {
                None
            };
            let mut by_session = resumed.as_ref().map_or_else(AckSessionMap::new, |s| (*s.by_session).clone());
            for act in parsed_new {
                acts_heap = acts_heap.saturating_add(exact_row_heap(&act));
                if let Some(ref mut map) = by_row {
                    fold_ack_act(map, &act);
                }
                fold_ack_session(&mut by_session, &act, acts.len());
                acts.push(act);
            }
            acts.shrink_to_fit();
            for v in by_session.values_mut() {
                v.shrink_to_fit();
            }
            by_session.shrink_to_fit();
            let (map_opt, by_row_heap) = match by_row {
                Some(m) => {
                    let b = exact_ack_map_bytes(&m);
                    (Some(Arc::new(m)), b)
                }
                None => (None, 0),
            };
            (Arc::new(acts), acts_heap, map_opt, by_row_heap, Arc::new(by_session), torn)
        }
    } else if let Some(snap) = &resumed {
        let (map_opt, by_row_heap) = if want_map && snap.by_row.is_none() {
            let m = build_ack_map(&snap.acts);
            let b = exact_ack_map_bytes(&m);
            (Some(Arc::new(m)), b)
        } else {
            (snap.by_row.as_ref().map(Arc::clone), snap.by_row_heap)
        };
        (Arc::clone(&snap.acts), snap.acts_heap, map_opt, by_row_heap, Arc::clone(&snap.by_session), snap.torn)
    } else {
        let (map_opt, by_row_heap) = if want_map {
            let m = empty_ack_map();
            let b = exact_ack_map_bytes(&m);
            (Some(m), b)
        } else {
            (None, 0)
        };
        (empty_acts(), 0, map_opt, by_row_heap, empty_session_map(), false)
    };

    let next_off = base_off + whole as u64;
    let snap_settled = settled_now.filter(|_| whole == slice.len() && next_off == size);
    let heap_bytes = compute_snap_heap_bytes(&acts_arc, acts_heap, by_row_heap, &sess_arc);
    let next_snap = Arc::new(AckSnap {
        dev,
        ino,
        off: next_off,
        mtime_ns,
        ctime_ns,
        settled: snap_settled,
        acts: Arc::clone(&acts_arc),
        acts_heap,
        by_row: map_opt.as_ref().map(Arc::clone),
        by_row_heap,
        by_session: Arc::clone(&sess_arc),
        heap_bytes,
        torn,
    });
    store_ack_snap(tails, path, next_snap, max_files, max_bytes);

    if torn {
        return torn_err();
    }
    let map_arc = map_opt.unwrap_or_else(empty_ack_map);
    if whole < slice.len() {
        return match ack_line(&slice[whole..]) {
            AckLine::Act(act) => {
                let mut acts = (*acts_arc).clone();
                let mut by_row = if need_map { (*map_arc).clone() } else { AckMap::new() };
                let mut by_session = (*sess_arc).clone();
                if need_map {
                    fold_ack_act(&mut by_row, &act);
                }
                fold_ack_session(&mut by_session, &act, acts.len());
                acts.push(act);
                (Arc::new(acts), Arc::new(by_row), Arc::new(by_session), None)
            }
            AckLine::Skip => (acts_arc, map_arc, sess_arc, None),
            AckLine::Torn => torn_err(),
        };
    }
    (acts_arc, map_arc, sess_arc, None)
}

/// Shared zero-clone view of a room's ack records (incrementally tailed and settled-statkey cached).
pub fn ack_acts_shared(store: &ChatStore, room: &str) -> (Arc<Vec<Row>>, Option<String>) {
    let (acts, _, _, fault) = ack_state(store, room, false);
    (acts, fault)
}

/// Shared zero-clone view of a room's ack records alongside its `{sid8 -> [indices]}` session index.
pub(crate) fn ack_acts_by_session(store: &ChatStore, room: &str) -> (Arc<Vec<Row>>, Arc<AckSessionMap>, Option<String>) {
    let (acts, _, by_session, fault) = ack_state(store, room, false);
    (acts, by_session, fault)
}

/// Shared zero-clone `{row id: {canonical seat / withdrawn:<seat>}}` ack index, updated incrementally per append.
pub fn ack_map_shared(store: &ChatStore, room: &str) -> (Arc<AckMap>, Option<String>) {
    let (_, by_row, _, fault) = ack_state(store, room, true);
    (by_row, fault)
}

#[cfg(test)]
thread_local! {
    pub(crate) static ACK_ACTS_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// read.py ack_acts: a room's ack records in the shape of the ack rows they replace, or the fault that hid them.
pub fn ack_acts(store: &ChatStore, room: &str) -> (Vec<Row>, Option<String>) {
    #[cfg(test)]
    ACK_ACTS_CLONES.with(|c| c.set(c.get() + 1));
    let (acts, fault) = ack_acts_shared(store, room);
    ((*acts).clone(), fault)
}

fn seat_shaped(name: &str) -> bool {
    let n = name.to_lowercase();
    let mut parts_ok = !n.is_empty() && n.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let mut prev_sep = false;
    for c in n.chars() {
        if c == '-' || c == '.' {
            if prev_sep {
                parts_ok = false;
            }
            prev_sep = true;
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() {
            prev_sep = false;
        } else {
            parts_ok = false;
        }
    }
    parts_ok && !prev_sep && (n.contains('-') || n.chars().any(|c| c.is_ascii_digit()))
}

/// The sender's own view: one item per (recipient, row).
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub room: String,
    pub to: String,
    pub state: String,
    pub ts: Option<Value>,
    pub why: Option<String>,
    pub dm: bool,
    pub text: String,
    pub owed: bool,
    pub close: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub items: Vec<Item>,
    pub total: usize,
    pub counts: BTreeMap<String, usize>,
    pub owed: usize,
    pub prose: usize,
    pub done_hidden: usize,
    pub overflow_unresolved: Vec<usize>,
    pub faults: Vec<Fault>,
    /// Earliest epoch second at which a non-owed ask becomes owed or a `done-unchecked` row hides.
    pub refresh_at: f64,
}

/// Outbound watchdog send-state reader (`pendingview.py _SEND_STATE` / `bind_send_state`).
pub type SendStateFn = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

fn send_state_slot() -> &'static std::sync::Mutex<Option<SendStateFn>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<SendStateFn>>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Bind (or unbind with `None`) the outbound watchdog's send-state reader (`pendingview.bind_send_state`).
pub fn bind_send_state(read: Option<SendStateFn>) {
    if let Ok(mut g) = send_state_slot().lock() {
        *g = read;
    }
}

fn send_note(seat: &str) -> Option<String> {
    let reader = send_state_slot().lock().ok()?.clone()?;
    let key = canonical(seat).unwrap_or_else(|| seat.to_string());
    reader(&key).filter(|s| !s.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirSig {
    entries: Vec<(String, u64, u64, i64, u64)>,
    dir_meta: Option<(u64, u64, i64)>,
}

fn dir_signature(path: &std::path::Path) -> DirSig {
    use std::os::unix::fs::MetadataExt;
    let dir_meta = std::fs::metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino(), m.mtime() * 1_000_000_000 + m.mtime_nsec()));
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if let Ok(m) = item.metadata() {
                entries.push((
                    name,
                    m.dev(),
                    m.ino(),
                    m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                    m.size(),
                ));
            }
        }
        entries.sort();
    }
    DirSig { entries, dir_meta }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectionStamp {
    chat_dir: std::path::PathBuf,
    after: i64,
    hide: i64,
    dirs: Vec<DirSig>,
}

fn projection_stamp(store: &ChatStore, settings: &Settings) -> ProjectionStamp {
    let inputs = [
        store.chat_dir.clone(),
        store.chat_dir.join("dm"),
        store.chat_dir.join(crate::store::STATE_SUBDIR),
        store.state_family_dir(crate::store::ACK_FAMILY),
        store.state_family_dir(crate::store::CURSOR_FAMILY),
        store.state_family_dir(crate::store::ROSTER_FAMILY),
        store.state_family_dir("seen"),
    ];
    ProjectionStamp {
        chat_dir: store.chat_dir.clone(),
        after: settings.int("chat.owed_ask_after_s"),
        hide: settings.int("chat.pending_done_hide_after_s"),
        dirs: inputs.iter().map(|p| dir_signature(p)).collect(),
    }
}

pub(crate) struct CachedProjection {
    stamp: ProjectionStamp,
    cached_at: f64,
    pub(crate) bytes: usize,
    shown: Shown,
}

fleetd_infra::heap_size!(Item; id, room, to, state, ts, why, text, close);

impl CachedProjection {
    // Count every item and watched directory entry, not a sample: a single long row can fill the budget.
    fn cost(stamp: &ProjectionStamp, shown: &Shown) -> usize {
        use fleetd_infra::heap::HeapSize;
        use std::mem::size_of;
        let dirs = stamp.dirs.iter().map(|d| {
            size_of::<DirSig>() + d.entries.iter().map(|e| std::mem::size_of_val(e) + e.0.capacity()).sum::<usize>()
        }).sum::<usize>();
        size_of::<Self>() + stamp.chat_dir.heap_bytes() + dirs
            + shown.items.iter().map(|i| size_of::<Item>() + i.heap_bytes()).sum::<usize>()
            + shown.overflow_unresolved.heap_bytes() + shown.counts.heap_bytes()
    }
}

/// A caller's projection namespace and hit counts. The store's owed index owns the payloads
/// together with queried lines so the two cannot each spend chat.owed_row_cache_bytes.
pub struct ProjectionCache {
    id: u64,
    stats: std::sync::Mutex<(u64, u64)>,
}

impl Default for ProjectionCache {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), stats: Default::default() }
    }
}

impl ProjectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> (u64, u64) {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }
}

type CursorEntry = Result<Option<Map<String, Value>>, Fault>;

/// Per-call memoization of roster lookups, cursor reads, and `.seen` stats (`pendingview.py memo`).
pub(crate) struct ConsumeMemo<'a> {
    found: BTreeSet<String>,
    roster_rows: HashMap<String, &'a Map<String, Value>>,
    cursors: HashMap<(String, String), CursorEntry>,
    last_seen: HashMap<String, Option<f64>>,
}

impl<'a> ConsumeMemo<'a> {
    pub(crate) fn new(rows: &'a Map<String, Value>) -> Self {
        let mut found = BTreeSet::new();
        let mut roster_rows = HashMap::new();
        for (k, v) in rows {
            if let Some(c) = canonical(k) {
                found.insert(c.clone());
                if let Some(obj) = v.as_object() {
                    roster_rows.entry(c).or_insert(obj);
                }
            }
        }
        Self { found, roster_rows, cursors: HashMap::new(), last_seen: HashMap::new() }
    }
}

pub struct Pending<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
}

/// `pendingview.owed_pairs`' fold: `{(row_id, folded_target): state}` over the non-`done-unchecked`
/// items, and the joined fault reasons. Shared by the uncached and the cached owed readers.
fn owed_fold(shown: &Shown) -> (BTreeMap<(String, String), String>, Option<String>) {
    let mut pairs = BTreeMap::new();
    for it in &shown.items {
        if it.state == "done-unchecked" {
            continue;
        }
        let target = canonical(&it.to).unwrap_or_else(|| it.to.to_lowercase());
        pairs.insert((it.id.clone(), target), it.state.clone());
    }
    let mut reasons: BTreeSet<String> = BTreeSet::new();
    for f in &shown.faults {
        reasons.insert(format!("{} {} {}", f.kind, f.r#where, f.reason));
    }
    let why = (!reasons.is_empty()).then(|| reasons.into_iter().collect::<Vec<_>>().join("; "));
    (pairs, why)
}

impl Pending<'_> {
    fn cursor(&self, room: &str, seat: &str, session: Option<&str>) -> Result<Option<Map<String, Value>>, Fault> {
        let mut name = format!("{}.cursor.{}", slug(room), seat_key(seat));
        if let Some(s) = session.filter(|s| !s.is_empty()) {
            name.push('.');
            name.extend(slug(s).chars().take(8));
        }
        let path = self.store.state_path("cursor", &name);
        let shown = path.to_string_lossy().to_string();
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(fault("cursor", &shown, crate::readop::py_exc_name(&e))),
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(c)) if c.get("off").is_some_and(Value::is_i64) => Ok(Some(c)),
            Ok(_) => Err(fault("cursor", &shown, "malformed")),
            Err(_) => Err(fault("cursor", &shown, "undecodable")),
        }
    }

    /// roster.py last_seen: the newest presence beat, else the roster row's own stamp.
    fn last_seen(&self, seat: &str, row: Option<&Map<String, Value>>) -> Option<f64> {
        let key = seat_key(seat);
        let stamps: Vec<f64> = [self.store.state_path("seen", &format!(".seen.{key}")), self.store.chat_dir.join(format!(".seen.{key}"))]
            .iter()
            .filter_map(|p| {
                std::fs::symlink_metadata(p)
                    .ok()
                    .filter(|m| m.file_type().is_file())?
                    .modified()
                    .ok()
            })
            .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64()))
            .collect();
        if let Some(max) = stamps.into_iter().reduce(f64::max) {
            return Some(max);
        }
        row.and_then(|r| r.get("last_seen")).and_then(Value::as_f64)
    }

    /// pendingview.consume_state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn consume_state(
        &self,
        m: &Row,
        owe: &Owe,
        recipient: &str,
        acks: &BTreeMap<(String, String), String>,
        memo: &mut ConsumeMemo<'_>,
        failed: bool,
        faults: &mut Vec<Fault>,
    ) -> String {
        let tid = get(m, "id");
        let rcf = canonical(recipient).unwrap_or_default();
        let scf = canonical(get(m, "from")).unwrap_or_default();
        if !tid.is_empty() && acks.get(&(tid.to_string(), scf)).map(String::as_str) == Some("withdrawn") {
            return "acted".into();
        }
        if !tid.is_empty() && acks.contains_key(&(tid.to_string(), rcf.clone())) {
            return "acted".into();
        }
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
            return "unknown".into();
        }
        let found = !rcf.is_empty() && memo.found.contains(&rcf);
        let row = (!rcf.is_empty()).then(|| memo.roster_rows.get(&rcf).copied()).flatten();
        let session = row.and_then(|r| r.get("session")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let cur_key = (owe.room.clone(), if rcf.is_empty() { recipient.to_string() } else { rcf.clone() });
        let cur = memo
            .cursors
            .entry(cur_key)
            .or_insert_with(|| match session.map(|s| self.cursor(&owe.room, recipient, Some(s))) {
                Some(Err(f)) => Err(f),
                Some(Ok(Some(c))) => Ok(Some(c)),
                _ => self.cursor(&owe.room, recipient, None),
            })
            .clone();
        let cur = match cur {
            Err(f) => {
                faults.push(f);
                return "unknown".into();
            }
            Ok(c) => c,
        };
        if !found {
            return "unresolved".into();
        }
        let same = cur.as_ref().is_some_and(|c| c.get("dev").and_then(Value::as_u64) == Some(owe.dev) && c.get("ino").and_then(Value::as_u64) == Some(owe.ino));
        let base = if same { cur.as_ref().and_then(|c| c.get("base")).and_then(Value::as_u64).unwrap_or(0) } else { 0 };
        if owe.end <= base {
            return "baselined".into();
        }
        if same && owe.end <= cur.as_ref().and_then(|c| c.get("off")).and_then(Value::as_u64).unwrap_or(0) {
            return "seen".into();
        }
        let seen_key = if rcf.is_empty() { recipient.to_string() } else { rcf };
        let ls = *memo.last_seen.entry(seen_key).or_insert_with(|| self.last_seen(recipient, row));
        if let (Some(ls), Some(mts)) = (ls, epoch(m.get("ts"))) {
            if ls as i64 > mts {
                return "seen".into();
            }
        }
        "sent".into()
    }

    /// `pendingview.owed_pairs`: `({(row_id, folded_target): state}, fault_why)` over all
    /// non-`done-unchecked` outbound pending pairs of `seat`.
    pub fn owed_pairs(&self, seat: &str) -> (BTreeMap<(String, String), String>, Option<String>) {
        owed_fold(&self.pending(seat, None))
    }

    /// [`owed_pairs`] over the cached projection ([`pending_cached`]): repeated reads reuse one
    /// [`ProjectionCache`] entry while every authority directory & setting stands unchanged, instead
    /// of re-running the owed index's catch-up (room listing, per-room metadata, alias map,
    /// changed-room re-reads) per read — the outbound remedy's owed reader on duty 9's clock.
    pub fn owed_pairs_cached(
        &self,
        cache: &ProjectionCache,
        seat: &str,
        now: Option<f64>,
    ) -> (BTreeMap<(String, String), String>, Option<String>) {
        owed_fold(&self.pending_cached(cache, seat, None, now))
    }

    /// Cached projection (`pendingview.pending` over `row_cache` / `refresh_at`). Reuses only
    /// while every authority directory & setting stands unchanged and `cached_at <= now < refresh_at`.
    pub fn pending_cached(&self, cache: &ProjectionCache, seat: &str, cap: Option<usize>, now: Option<f64>) -> Shown {
        use crate::owedindex::{with_row_cache, CacheKey, Cached};
        let limit = || self.settings.usize("chat.owed_row_cache_bytes");
        let now_s = now.unwrap_or_else(|| crate::readop::now_epoch() as f64);
        let key = CacheKey::Projection(cache.id, canonical(seat).unwrap_or_default(), cap);
        let cap_bytes = limit();
        let stamp = (cap_bytes > 0).then(|| projection_stamp(self.store, self.settings));
        let hit = with_row_cache(self.store, cap_bytes, |rows| {
            let Cached::Projection(p) = rows.get(&key)? else { return None };
            (Some(&p.stamp) == stamp.as_ref() && p.cached_at <= now_s && now_s < p.shown.refresh_at)
                .then(|| p.shown.clone())
        });
        if let Ok(mut stats) = cache.stats.lock() {
            if hit.is_some() { stats.0 += 1; } else { stats.1 += 1; }
        }
        if let Some(shown) = hit { return shown; }
        // pending_at queries this same index; hold no cache lock while computing the projection.
        let shown = self.pending_at(seat, cap, now_s);
        if let Some(stamp) = stamp.filter(|s| shown.faults.is_empty() && *s == projection_stamp(self.store, self.settings)) {
            let bytes = CachedProjection::cost(&stamp, &shown);
            let current = limit();
            with_row_cache(self.store, current, |rows| {
                if bytes <= current {
                    let entry = CachedProjection { stamp, cached_at: now_s, bytes, shown: shown.clone() };
                    rows.insert(key, Cached::Projection(Box::new(entry)));
                }
            });
        }
        shown
    }

    /// pendingview._pending.
    pub fn pending(&self, seat: &str, cap: Option<usize>) -> Shown {
        self.pending_at(seat, cap, crate::readop::now_epoch() as f64)
    }

    pub fn pending_at(&self, seat: &str, cap: Option<usize>, now_f: f64) -> Shown {
        let auth = crate::readop::AuthorizedSeat::for_seat(self.store, seat, false);
        self.pending_at_authorized(&auth, cap, now_f)
    }

    pub(crate) fn pending_at_authorized(
        &self,
        auth: &crate::readop::AuthorizedSeat,
        cap: Option<usize>,
        now_f: f64,
    ) -> Shown {
        let mut sender_names: BTreeSet<String> = auth.aliases.iter().filter_map(|a| canonical(a)).collect();
        if let Some(scf) = canonical(&auth.seat) {
            sender_names.insert(scf);
        }
        let (rows, failed) = roster::roster_checked(self.store);
        let mut faults = Vec::new();
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
        }
        let mut batch = crate::owedindex::query_batch(
            self.store,
            &[
                crate::owedindex::Query::From(sender_names.clone()),
                crate::owedindex::Query::To { names: sender_names.clone(), only_from_fold: Some(ASK_CLOSE) },
            ],
            &mut faults,
        );
        let closed: Vec<_> = batch
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|o| {
                crate::readop::dm_row_party_allowed(
                    self.store,
                    &auth.dm_lanes,
                    None,
                    &o.room,
                    &o.row,
                    auth.read_any_lane,
                )
            })
            .collect();
        let owes: Vec<_> = batch
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|o| {
                crate::readop::dm_row_party_allowed(
                    self.store,
                    &auth.dm_lanes,
                    Some(&auth.aliases),
                    &o.room,
                    &o.row,
                    auth.read_any_lane,
                )
            })
            .collect();
        let touched_rooms: BTreeSet<String> = owes.iter().chain(closed.iter()).map(|o| slug(&o.room)).collect();
        crate::readop::filter_dm_faults(self.store, &mut faults, &auth.dm_lanes, &touched_rooms, auth.read_any_lane);
        let keys = roster_keys(&rows);
        let mut memo = ConsumeMemo::new(&rows);
        let no_acks = BTreeMap::new();
        let mut prose = 0;
        let mut items = Vec::new();
        let mut asked_of = Vec::new();
        let mut seen_rows = BTreeSet::new();
        for owe in &owes {
            let m = &owe.row;
            let room = slug(&owe.room);
            if !owe.rid.is_empty() && !seen_rows.insert((room.clone(), owe.rid.clone())) {
                continue;
            }
            if room.starts_with(crate::store::DM_PREFIX) && !truthy(m.get("dm")) {
                continue;
            }
            for (cf, shown) in recipients(m, &keys, true) {
                if sender_names.iter().any(|a| recipient_matches(&cf, a)) || !owe.to.contains(&cf) {
                    continue;
                }
                if !failed && !truthy(m.get("dm")) && !keys.contains_key(&cf) && !seat_shaped(&cf) {
                    prose += 1;
                    continue;
                }
                let mut row_faults = Vec::new();
                let st = self.consume_state(m, owe, &shown, &no_acks, &mut memo, failed, &mut row_faults);
                faults.extend(row_faults.iter().cloned());
                if st == "acted" {
                    continue;
                }
                let why = (st == "unknown").then(|| match row_faults.first() {
                    Some(f) => format!("{} unreadable", f.kind),
                    None => "an input was unreadable".into(),
                });
                let asked = (st == "sent" || st == "seen") && is_ask(m, std::slice::from_ref(&cf));
                asked_of.push(asked);
                items.push(Item {
                    id: get(m, "id").to_string(),
                    room: room.clone(),
                    to: shown,
                    state: st,
                    ts: m.get("ts").cloned(),
                    why,
                    dm: truthy(m.get("dm")),
                    text: text_of(m).to_string(),
                    owed: false,
                    close: None,
                });
            }
        }
        let mut done = Vec::new();
        for owe in &closed {
            let m = &owe.row;
            let Some(c) = m.get("closes").and_then(Value::as_object) else { continue };
            done.push(Item {
                id: c.get("ask").map(crate::render::py_str).unwrap_or_default(),
                room: slug(&owe.room),
                to: c.get("by").map(crate::render::py_str).unwrap_or_else(|| "?".into()),
                state: "done-unchecked".into(),
                ts: m.get("ts").cloned(),
                why: None,
                dm: truthy(m.get("dm")),
                text: c.get("evidence").map(crate::render::py_str).unwrap_or_default(),
                owed: false,
                close: m.get("id").and_then(Value::as_str).map(str::to_string),
            });
        }
        let now = now_f as i64;
        let after = self.settings.int("chat.owed_ask_after_s");
        let mut refresh_at = f64::INFINITY;
        for (it, asked) in items.iter_mut().zip(asked_of) {
            let at = epoch(it.ts.as_ref());
            let is_asked = asked && at.is_some();
            it.owed = is_asked && at.is_some_and(|a| now_f - (a as f64) >= after as f64);
            if is_asked && !it.owed {
                if let Some(a) = at {
                    refresh_at = refresh_at.min((a + after) as f64);
                }
            }
        }
        items.sort_by(|a, b| {
            let ka = (a.ts.is_none() || a.ts.as_ref().is_some_and(Value::is_null), a.ts.as_ref().map(crate::render::py_str).unwrap_or_default());
            let kb = (b.ts.is_none() || b.ts.as_ref().is_some_and(Value::is_null), b.ts.as_ref().map(crate::render::py_str).unwrap_or_default());
            ka.cmp(&kb)
        });
        let hide = self.settings.int("chat.pending_done_hide_after_s");
        let total_done = done.len();
        let mut fresh_done: Vec<Item> = Vec::new();
        for it in done {
            let at = epoch(it.ts.as_ref());
            if hide > 0 && at.is_some_and(|a| now_f - (a as f64) >= hide as f64) {
                continue;
            }
            if hide > 0 {
                if let Some(a) = at {
                    refresh_at = refresh_at.min((a + hide) as f64);
                }
            }
            fresh_done.push(it);
        }
        let _ = now;
        let tier = |s: &str| match s {
            "sent" | "seen" => 0,
            "baselined" | "unresolved" => 3,
            _ => 1,
        };
        items.sort_by_key(|x| tier(&x.state));
        let (low, rest): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|x| tier(&x.state) < 2);
        let done_hidden = total_done - fresh_done.len();
        let mut all: Vec<Item> = low;
        all.extend(fresh_done);
        all.extend(rest.into_iter().filter(|x| tier(&x.state) > 2));
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for it in &all {
            *counts.entry(it.state.clone()).or_default() += 1;
        }
        if done_hidden > 0 {
            counts.insert("done-unchecked".into(), total_done);
        }
        let owed = all.iter().filter(|it| it.owed).count();
        let total = all.len();
        let overflow_unresolved = match cap {
            Some(c) => (c..total).filter(|&i| all[i].state == "unresolved").collect(),
            None => Vec::new(),
        };
        let mut dedup = Vec::new();
        for f in faults {
            if !dedup.contains(&f) {
                dedup.push(f);
            }
        }
        Shown { items: all, total, counts, owed, prose, done_hidden, overflow_unresolved, faults: dedup, refresh_at }
    }

    /// pendingview.render_pending.
    pub fn render(&self, seat: &str) -> Vec<String> {
        let auth = crate::readop::AuthorizedSeat::for_seat(self.store, seat, false);
        self.render_authorized(&auth)
    }

    pub(crate) fn render_authorized(&self, auth: &crate::readop::AuthorizedSeat) -> Vec<String> {
        let seat = auth.seat.as_str();
        let shown = self.pending_at_authorized(auth, Some(50), crate::readop::now_epoch() as f64);
        let Shown { items, total, counts, owed, prose, done_hidden, overflow_unresolved, faults, .. } = shown;
        if items.is_empty() && faults.is_empty() {
            return vec!["fleet chat: nothing outbound is waiting — every addressed message you sent was answered or acked ✓".into()];
        }
        let now = crate::readop::now_epoch();
        let c = |k: &str| counts.get(k).copied().unwrap_or(0);
        let after = self.settings.int("chat.owed_ask_after_s");
        let mut head = format!("{} SENT-not-SEEN, {} SEEN-not-ACTED", c("sent"), c("seen"));
        if owed > 0 {
            head += &format!(" ({owed} OWED: an [ACT] ask unanswered past {}m, marked ●)", after / 60);
        }
        if c("done-unchecked") > 0 {
            let hidden = if done_hidden > 0 { format!("; {done_hidden} older than {} not listed", fmt_age(self.settings.int("chat.pending_done_hide_after_s"))) } else { String::new() };
            head += &format!(", {} DONE-UNCHECKED (closed with evidence you have not checked{hidden})", c("done-unchecked"));
        }
        if c("unresolved") > 0 {
            head += &format!(", {} UNRESOLVED (no roster row)", c("unresolved"));
        }
        if prose > 0 {
            head += &format!(", {prose} @word(s) no seat could carry not listed");
        }
        if c("baselined") > 0 {
            head += &format!(", {} BASELINED (yours to repost)", c("baselined"));
        }
        if c("unknown") > 0 {
            head += &format!(", {} UNKNOWN (a read failed)", c("unknown"));
        }
        let listed: Vec<&Item> = items.iter().take(50).collect();
        let shown_note = if total > listed.len() {
            let dated = listed.iter().all(|it| it.ts.as_ref().is_some_and(|t| truthy(Some(t))));
            format!(" — showing {}{}; {} more not listed", listed.len(), if dated { " (unanswered first, oldest first)" } else { "" }, total - listed.len())
        } else {
            String::new()
        };
        let mut out = vec![format!(
            "fleet chat pending (as {}) — OUTBOUND: {total} addressed {} YOU SENT awaiting consume by the recipient ({head}){shown_note}. This is NOT your inbox: \u{60}fleet chat read --dm\u{60} is, your DM lane and every row addressed to you in a room. \u{60}fleet chat read --room ROOM\u{60} reads one room.",
            seat_label(seat),
            if total == 1 { "delivery" } else { "deliveries" }
        )];
        let where_of = |it: &Item| if it.dm { "dm".to_string() } else if it.room == "main" { "main".to_string() } else { format!("#{}", it.room) };
        let age_of = |it: &Item| epoch(it.ts.as_ref()).map(|s| fmt_age(now - s)).unwrap_or_else(|| "?".into());
        let short = |s: &str| s.chars().take(8).collect::<String>();
        let mut sending: BTreeMap<String, Option<String>> = BTreeMap::new();
        for it in &listed {
            let w = where_of(it);
            if it.state == "done-unchecked" {
                out.push(format!("  ✓ DONE-UNCHECKED {:<8} ← {:<14} {:<7} {:>4}  {} — check it, then \u{60}fleet chat ack {}\u{60}", short(&it.id), seat_label(&it.to), w, age_of(it), clip(&launder(&it.text), 80), it.close.clone().unwrap_or_default()));
                continue;
            }
            if it.state == "unknown" {
                let to = if it.to.is_empty() { "?".into() } else { seat_label(&it.to) };
                out.push(format!("  ⚠ UNKN  {:<8}   {:<14} {:<7}        {} — state UNKNOWN, NOT consumed", short(&it.id), to, w, it.why.clone().unwrap_or_else(|| "an input was unreadable".into())));
                continue;
            }
            let (glyph, st) = if it.owed {
                ("●", "OWED")
            } else {
                match it.state.as_str() {
                    "unresolved" => ("◌", "UNRES"),
                    "sent" => ("○", "SENT"),
                    "baselined" => ("▣", "BASED"),
                    _ => ("◐", "SEEN"),
                }
            };
            out.push(format!("  {glyph} {st:<5} {:<8} → {:<14} {:<7} {:>4}  {}", short(&it.id), seat_label(&it.to), w, age_of(it), clip(&launder(&it.text), 60)));
            if it.state == "sent" || it.state == "seen" {
                let note = sending.entry(it.to.clone()).or_insert_with(|| send_note(&it.to));
                if let Some(note) = note.as_deref() {
                    out.push(format!("      ⚠ @{} {note}", seat_label(&it.to)));
                }
            }
        }
        if !overflow_unresolved.is_empty() {
            out.push(format!("  no roster row ({} more past cap — clear with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}--expire-older <dur>\u{60}):", overflow_unresolved.len()));
            for &i in overflow_unresolved.iter().take(50) {
                let it = &items[i];
                out.push(format!("  ◌ UNRES {:<8} → {:<14} {:<7} {:>4}  {}", short(&it.id), seat_label(&it.to), where_of(it), age_of(it), clip(&launder(&it.text), 60)));
            }
            if overflow_unresolved.len() > 50 {
                out.push(format!("    … and {} more rows to names with no roster row", overflow_unresolved.len() - 50));
            }
        }
        out.extend(fault_lines(&faults));
        let mut states: BTreeSet<&str> = BTreeSet::new();
        for it in &listed {
            states.insert(if it.owed {
                "OWED"
            } else {
                match it.state.as_str() {
                    "unknown" => "UNKN",
                    "unresolved" => "UNRES",
                    "sent" => "SENT",
                    "baselined" => "BASED",
                    "done-unchecked" => "DONE-UNCHECKED",
                    _ => "SEEN",
                }
            });
            if it.owed {
                states.insert(if it.state == "sent" { "SENT" } else { "SEEN" });
            }
        }
        if !overflow_unresolved.is_empty() {
            states.insert("UNRES");
        }
        let undated = listed.iter().copied().chain(overflow_unresolved.iter().map(|&i| &items[i])).any(|it| it.state != "unknown" && it.state != "done-unchecked" && epoch(it.ts.as_ref()).is_none());
        if undated {
            states.insert("UNDATED");
        }
        for (state, line) in LEGEND {
            if state.is_none_or(|s| states.contains(s)) {
                out.push(line.to_string());
            }
        }
        out.iter().flat_map(|l| l.split('\n').map(str::to_string).collect::<Vec<_>>()).collect()
    }
}

/// `pendingview.INVITE_TAG`.
pub const INVITE_TAG: &str = "[MELD-INVITE e:";

/// `pendingview.is_ask`: an `[ACT]` ask or obligation page (`tags::paged_ask`) of one of `names`.
pub fn is_ask(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let Some(text) = row.get("text").and_then(Value::as_str) else { return false };
    let from = get(row, "from");
    if names.iter().any(|n| recipient_matches(from, n)) {
        return false;
    }
    if crate::tags::paged_ask(row) {
        if truthy(row.get("dm")) {
            let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
            if !names.iter().any(|n| recipient_matches(&dm, n)) {
                return false;
            }
        }
        return crate::tags::form(row).is_some_and(|items| {
            items.iter().any(|item| {
                item.get("tag").and_then(Value::as_str) == Some("ask")
                    && item
                        .get("attrs")
                        .and_then(|a| a.get("of"))
                        .and_then(Value::as_str)
                        .is_some_and(|of| names.iter().any(|n| recipient_matches(crate::tags::bare(of), n)))
            })
        });
    }
    if !address::declared_act(text) {
        return false;
    }
    if truthy(row.get("dm")) {
        let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
        return names.iter().any(|n| recipient_matches(&dm, n));
    }
    if names.iter().any(|n| recipient_matches(get(row, "rfrom"), n)) {
        return true;
    }
    let lead = address::lead_tokens(text);
    address::addressed_tokens(&lead).iter().chain(lead_mentions(&lead).iter()).any(|t| names.iter().any(|n| recipient_matches(t.trim_end_matches('.'), n) || t.to_lowercase().starts_with(&format!("{}/", n.to_lowercase()))))
}

/// `pendingview.is_invite`: a `[MELD-INVITE e:N]` row that `@`-addresses one of `names` in its lead.
pub fn is_invite(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let Some(text) = row.get("text").and_then(Value::as_str) else {
        return false;
    };
    if !text.contains(INVITE_TAG) || names.iter().any(|n| recipient_matches(get(row, "from"), n)) {
        return false;
    }
    if truthy(row.get("dm")) {
        let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
        if !names.iter().any(|n| recipient_matches(&dm, n)) {
            return false;
        }
    }
    let lead = address::lead_tokens(text);
    lead.contains(INVITE_TAG)
        && address::addressed_tokens(&lead)
            .iter()
            .chain(lead_mentions(&lead).iter())
            .any(|t| names.iter().any(|n| recipient_matches(t.trim_end_matches('.'), n)))
}

fn lead_mentions(lead: &str) -> Vec<String> {
    lead.split(|c: char| !(c.is_ascii_alphanumeric() || "@._-/".contains(c))).filter_map(|w| w.strip_prefix('@')).map(str::to_string).collect()
}

/// pendingview._fmt_age.
pub fn fmt_age(seconds: i64) -> String {
    let s = seconds.max(0);
    match s {
        0..=59 => "<1m".into(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// pendingview.fault_lines.
pub fn fault_lines(faults: &[Fault]) -> Vec<String> {
    if faults.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("  ⚠ THIS VIEW IS INCOMPLETE — {} input{} could not be read, so nothing below may be called absent:", faults.len(), if faults.len() != 1 { "s" } else { "" })];
    for f in faults.iter().take(5) {
        let w: String = f.r#where.chars().take(28).collect();
        out.push(format!("    {:<14} {:<28} {}", f.kind, w, f.reason));
    }
    if faults.len() > 5 {
        out.push(format!("    … and {} more unread input", faults.len() - 5));
    }
    out
}

const LEGEND: [(Option<&str>, &str); 9] = [
    (Some("DONE-UNCHECKED"), "  ✓ DONE-UNCHECKED = they acked your [ACT] ask done with the evidence shown (a row, a sha, a task); it stays here until you check that and ack the row that told you (\u{60}fleet chat ack <that id>\u{60})"),
    (Some("SENT"), "  ○ SENT = written, not past their cursor and not answered — they close it with \u{60}fleet chat ack <id> [<id> ...] done|blocked\u{60} (an [ACT] ask: one id, done with --reply ROWID, --sha SHA or --task ID)"),
    (Some("SEEN"), "  ◐ SEEN = surfaced, not answered and not acted — they close it the same way, \u{60}fleet chat ack <id> done|blocked\u{60}"),
    (None, "  an answered row leaves this list (a reply to it, or a later row of theirs naming you): your inbox (\u{60}fleet chat read --dm\u{60}) lists the answer; you can clear your own outbound rows with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}--expire-older <dur>\u{60}"),
    (Some("OWED"), "  ● OWED = an [ACT] ask SEEN or SENT with no answer from them (no reply, no post naming you, no ack) past chat.owed_ask_after_s; counted in its state above and marked among them. An ask posted after their first owed-ask scan is also said to them again at their next tool boundary; an earlier one is listed here only"),
    (Some("UNRES"), "  ◌ UNRES = no roster row answers that @name — retired, a typo, or a live seat that has not joined; clear with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}fleet chat pending --expire-older <dur>\u{60}"),
    (Some("BASED"), "  ▣ BASED = posted BEFORE they joined, so deliver skipped it and never reaches back; they cannot ack a row nobody showed them. THIS ONE IS YOURS — repost, re-address, or \u{60}fleet chat pending --withdraw <id>\u{60}"),
    (Some("UNKN"), "  ⚠ UNKN = a read failed, so this row's state was never measured; the line names which input"),
    (Some("UNDATED"), "  age ? = the row carries NO timestamp — undated, not new"),
];

/// ack.py parse_withdraw_duration: positive seconds for `30m`, `24h`, `4d`, `1w`.
pub fn parse_withdraw_duration(spec: &str) -> Option<f64> {
    let s = spec.trim().to_lowercase();
    let unit = match s.chars().last()? {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        'd' => 86400.0,
        'w' => 604800.0,
        _ => return None,
    };
    let num = &s[..s.len() - 1];
    let (int, frac) = num.split_once('.').map_or((num, None), |(a, b)| (a, Some(b)));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let secs = num.parse::<f64>().ok()? * unit;
    (secs > 0.0).then_some(secs)
}

/// One act on rows of one room, as ack.py _record writes it. `evidence` keeps the caller's CLI
/// flag order (Python's insertion-ordered dict), never sorted.
pub struct Act<'a> {
    pub seat: &'a str,
    pub keys: &'a [String],
    pub state: &'a str,
    pub session: Option<&'a str>,
    pub note: Option<&'a str>,
    pub evidence: Option<&'a [(String, String)]>,
}

pub fn encode(act: &Act<'_>) -> std::io::Result<Vec<u8>> {
    use fleetd_infra::pyjson::PyJson;
    let Act { seat, keys, state, session, note, evidence } = *act;
    let mut pairs: Vec<(String, PyJson)> = Vec::new();
    if let Some(ev) = evidence.filter(|e| !e.is_empty()) {
        pairs.push((
            "evidence".to_string(),
            PyJson::Object(ev.iter().map(|(k, v)| (k.clone(), PyJson::str(v))).collect()),
        ));
    }
    if let Some(n) = note.filter(|n| !n.is_empty()) {
        pairs.push(("note".to_string(), PyJson::str(n)));
    }
    pairs.push(("row".to_string(), PyJson::str(&keys[0])));
    if keys.len() > 1 {
        pairs.push((
            "rows".to_string(),
            PyJson::Array(keys.iter().map(|k| PyJson::str(k)).collect()),
        ));
    }
    pairs.push(("seat".to_string(), PyJson::str(seat)));
    if let Some(s) = session.filter(|s| !s.is_empty()) {
        pairs.push(("session".to_string(), PyJson::str(&slug(s).chars().take(8).collect::<String>())));
    }
    pairs.push(("state".to_string(), PyJson::str(state)));
    pairs.push(("ts".to_string(), PyJson::str(&crate::store::now_ts())));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut line = fleetd_infra::pyjson::dumps_utf8(&PyJson::Object(pairs)).into_bytes();
    line.push(b'\n');
    Ok(line)
}

/// ack.py _record: one ack-state record per act.
pub fn record(store: &ChatStore, room: &str, act: &Act<'_>) -> std::io::Result<()> {
    use std::io::Write;
    let path = store.ack_path(room);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = encode(act)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    let mut fh = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)?;
    if !fh.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ack state is not a regular file",
        ));
    }
    fh.write_all(&line)
}

impl Pending<'_> {
    fn withdraw_room(&self, room: &str, targets: &[String], seat: &str, session: Option<&str>) -> Result<(Vec<String>, Vec<String>), String> {
        let (acts, f) = ack_acts_shared(self.store, room);
        if let Some(f) = f {
            return Err(format!("the withdraw in #{room} was not recorded ({f}); nothing in that room was withdrawn, retry"));
        }
        let aliases = roster::aliases_for(self.store, seat);
        let mut already_set = BTreeSet::new();
        for x in acts.iter() {
            if get(x, "ackstate") == "withdrawn"
                && aliases.iter().any(|a| recipient_matches(get(x, "from"), a))
            {
                already_set.extend(ack_ids(x));
            }
        }
        let (already, fresh): (Vec<String>, Vec<String>) = targets.iter().cloned().partition(|t| already_set.contains(t));
        if !fresh.is_empty() {
            record(self.store, room, &Act { seat, keys: &fresh, state: "withdrawn", session, note: None, evidence: None }).map_err(|e| {
                format!("the withdraw of {} in #{room} was not recorded (ack state unwritable ({})); nothing in that room was withdrawn, retry", fresh[0].chars().take(8).collect::<String>(), crate::readop::py_exc_name(&e))
            })?;
        }
        Ok((fresh, already))
    }

    /// ack.py render_withdraw.
    pub fn render_withdraw(&self, target: &str, seat: &str, session: Option<&str>) -> (Vec<String>, Vec<String>, i64) {
        let tid = target.trim();
        if tid.is_empty() {
            return (Vec::new(), vec!["fleet chat: --withdraw needs a message id (fleet chat pending shows ids)".into()], 2);
        }
        let fail = |e: String| (Vec::new(), vec![format!("fleet chat: {e} — nothing was withdrawn")], 1);
        let (rid, room) = match crate::locate::locate_rows(self.store, &[tid.to_string()], "withdraw").into_iter().next() {
            Some(Ok(found)) => found,
            Some(Err(e)) => return fail(e),
            None => return fail("--withdraw needs a message id (fleet chat pending shows ids)".into()),
        };
        let Some(m) = crate::span_index::find_first_obj_by_id_path(
            &self.store.room_key_path(&slug(&room)),
            &rid,
        )
        .ok()
        .flatten() else {
            return fail(format!("no message matches id {} (fleet chat read)", crate::render::py_repr(&json!(tid))));
        };
        let aliases = roster::aliases_for(self.store, seat);
        let is_sender = crate::readop::is_dm_sender(&aliases, &m);
        if slug(&room).starts_with(crate::store::DM_PREFIX) && !is_sender {
            let my_lanes = crate::readop::own_dm_lanes(self.store, seat);
            if !crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &room) {
                return fail(format!(
                    "{} is in a private DM lane — only the sender can withdraw an outbound row",
                    rid.chars().take(8).collect::<String>()
                ));
            }
        }
        if truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient")) {
            return fail(format!("{} is not an outbound addressed message — nothing to withdraw", rid.chars().take(8).collect::<String>()));
        }
        if !is_sender {
            return fail(format!("{} was sent by {}, not you ({}) — only the sender can withdraw an outbound row", rid.chars().take(8).collect::<String>(), seat_label(if get(&m, "from").is_empty() { "?" } else { get(&m, "from") }), seat_label(seat)));
        }
        let lock = match self.store.room_lock(&room) {
            Ok(l) => l,
            Err(e) => return fail(format!("the withdraw in #{room} was not recorded (the room stayed locked: {e}); retry")),
        };
        let eff_session = session.filter(|_| !crate::delivery::delegate_marked(self.settings, self.store, session));
        let res = self.withdraw_room(&room, std::slice::from_ref(&rid), seat, eff_session);
        drop(lock);
        let (written, _) = match res {
            Ok(r) => r,
            Err(e) => return fail(e),
        };
        let rid8: String = rid.chars().take(8).collect();
        let w = if truthy(m.get("dm")) { "dm".to_string() } else if room == "main" { "main".into() } else { format!("#{room}") };
        if written.is_empty() {
            return (vec![format!("fleet chat: {rid8} in {w} was already withdrawn")], Vec::new(), 0);
        }
        (vec![format!("fleet chat: withdrew {rid8} in {w} — original row preserved in ledger; leaves \u{60}fleet chat pending\u{60}")], Vec::new(), 0)
    }

    /// ack.py render_expire_older.
    pub fn render_expire_older(&self, spec: &str, seat: &str, session: Option<&str>) -> (Vec<String>, Vec<String>, i64) {
        let Some(secs) = parse_withdraw_duration(spec) else {
            return (Vec::new(), vec![format!("fleet chat: --expire-older needs a positive duration like 30m, 24h, or 4d (got {})", crate::render::py_repr(&json!(spec)))], 2);
        };
        let now = crate::readop::now_epoch() as f64;
        let shown = self.pending(seat, None);
        let mut by_room: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for it in &shown.items {
            if it.state == "done-unchecked" || it.id.is_empty() || it.room.is_empty() {
                continue;
            }
            let Some(stamp) = epoch(it.ts.as_ref()) else { continue };
            if now - (stamp as f64) < secs {
                continue;
            }
            let ids = by_room.entry(it.room.clone()).or_default();
            if !ids.contains(&it.id) {
                ids.push(it.id.clone());
            }
        }
        let eff_session = session.filter(|_| !crate::delivery::delegate_marked(self.settings, self.store, session));
        let mut written = Vec::new();
        for (room, ids) in &by_room {
            let lock = match self.store.room_lock(room) {
                Ok(l) => l,
                Err(e) => return (Vec::new(), vec![format!("fleet chat: the withdraw in #{room} was not recorded (the room stayed locked: {e}); retry")], 1),
            };
            let res = self.withdraw_room(room, ids, seat, eff_session);
            drop(lock);
            match res {
                Ok((w, _)) => written.extend(w),
                Err(e) => return (Vec::new(), vec![format!("fleet chat: {e}")], 1),
            }
        }
        let notes = fault_lines(&shown.faults);
        if written.is_empty() {
            return (vec![format!("fleet chat: no outbound pending rows older than {} to withdraw", spec.trim())], notes, 0);
        }
        let list = written.iter().take(20).map(|r| r.chars().take(8).collect::<String>()).collect::<Vec<_>>().join(", ");
        let more = if written.len() > 20 { format!(" (+{} more)", written.len() - 20) } else { String::new() };
        (vec![format!("fleet chat: withdrew {} outbound pending row{} older than {} ({list}{more}) — original rows preserved in ledger", written.len(), if written.len() == 1 { "" } else { "s" }, spec.trim())], notes, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ack_rows(store: &ChatStore, room: &str, count: usize) -> std::path::PathBuf {
        let path = store.ack_path(room);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::with_capacity(count * 128);
        for i in 0..count {
            let line = json!({
                "row": format!("{room}-{i:08x}"),
                "seat": "seat-a",
                "state": "done",
                "ts": "2026-12-07T00:00:00Z",
                "note": format!("ack-note-{i:04}"),
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn durations_and_ages_parse_and_format() {
        assert_eq!(parse_withdraw_duration("30m"), Some(1800.0));
        assert_eq!(parse_withdraw_duration("1.5h"), Some(5400.0));
        assert_eq!(parse_withdraw_duration("0d"), None);
        assert_eq!(parse_withdraw_duration("4x"), None);
        assert_eq!((fmt_age(5), fmt_age(120), fmt_age(7200), fmt_age(200000)), ("<1m".into(), "2m".into(), "2h".into(), "2d".into()));
        assert!(seat_shaped("seat-a") && seat_shaped("gpt5") && !seat_shaped("tokens") && !seat_shaped("gmail.com"));
    }

    #[test]
    fn a_reply_or_a_later_row_naming_the_sender_answers_an_ask() {
        let row = |v: Value| v.as_object().cloned().unwrap();
        let mut said = Said::default();
        let place = ("ops".to_string(), 1, 1);
        said.add(&row(json!({"from": "b", "reply_to": "aaaaaaaaaaaa", "text": "x"})), &place, 50);
        assert!(said.answered("b", "aaaaaaaaaaaa", "a", &place, 10, None));
        said.add(&row(json!({"from": "c", "text": "done @a"})), &place, 80);
        assert!(said.answered("c", "bbbbbbbbbbbb", "a", &place, 70, None));
        assert!(!said.answered("c", "bbbbbbbbbbbb", "a", &place, 90, None), "a naming row before the ask answers nothing");
    }

    #[test]
    fn a_sealed_verdict_tags_re_answers_the_row_it_names() {
        let row = |v: Value| v.as_object().cloned().unwrap();
        let verdict = row(json!({"from": "seat-a", "id": "verdict1", "text": "<verdict re=\"askrow00001\" is=\"answer\">done</verdict>",
            "tagged": [{"tag": "verdict", "attrs": {"re": "askrow00001", "is": "answer"}}]}));
        let (ids, named) = answer_of(&verdict);
        assert!(ids.contains("askrow00001"), "a verdict tag's re= answers that row: {ids:?}");
        assert!(named.is_empty());
        assert!(crate::tags::answer_ids(None).is_empty());
        assert!(crate::tags::answer_ids(Some(&json!([{"tag": "say", "attrs": {"re": "x"}}]))).is_empty());
        assert!(crate::tags::answer_ids(Some(&json!([{"tag": "verdict", "attrs": {}}]))).is_empty());
    }

    #[test]
    fn ack_acts_settled_and_concurrent_reads_do_not_reread_whole_file() {
        use std::sync::Barrier;
        use std::time::Duration;

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar line")
        };

        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-speed-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/ack")).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let ack_path = store.ack_path("room");
        let mut body = String::with_capacity(550_000);
        for i in 0..3_000u64 {
            let rid = format!("{:016x}", 0x1000_0000_0000_0000u64 + i);
            let line = json!({
                "note": format!("done-step-padding-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"),
                "row": rid,
                "seat": "seat-a",
                "state": "done",
                "ts": "2026-12-07T00:00:00Z",
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        assert!(body.len() > 450_000, "fixture ack file len={}", body.len());
        std::fs::write(&ack_path, &body).unwrap();

        // Shift thread-local clock past statkey's 2s racy window without sleeping.
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Warm the tail cache and prove zero-clone Arc sharing on settled steady state.
        let (warm, fault) = ack_acts_shared(&store, "room");
        assert!(fault.is_none());
        assert_eq!(warm.len(), 3_000);
        let (warm2, fault2) = ack_acts_shared(&store, "room");
        assert!(fault2.is_none());
        assert!(Arc::ptr_eq(&warm, &warm2), "settled ack_acts_shared must reuse the same Arc without cloning");
        let (map1, mf1) = ack_map_shared(&store, "room");
        let (map2, mf2) = ack_map_shared(&store, "room");
        assert!(mf1.is_none() && mf2.is_none());
        assert_eq!(map1.len(), 3_000);
        assert!(Arc::ptr_eq(&map1, &map2), "settled ack_map_shared must reuse the same Arc without recomputing");

        // Concurrent readers must NEVER evict the cached tail and trigger whole-file re-reads.
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let b = Arc::clone(&barrier);
            let r = root.clone();
            handles.push(std::thread::spawn(move || {
                let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
                let s = ChatStore::new(&r, &r);
                b.wait();
                let before = rchar();
                for _ in 0..20 {
                    let (acts, err) = ack_acts(&s, "room");
                    assert!(err.is_none());
                    assert_eq!(acts.len(), 3_000);
                }
                rchar().saturating_sub(before)
            }));
        }
        let total_rchar: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(
            total_rchar < 16_384,
            "8 concurrent threads x 20 ack_acts on settled 500 KB file read {total_rchar} bytes (expected < 16 KB; remove-on-read thrashing re-reads multi-MB)"
        );

        // Incremental append must read O(change) bytes and surface immediately.
        let b0 = rchar();
        record(
            &store,
            "room",
            &Act {
                seat: "seat-b",
                keys: &["ffffffff00000001".to_string()],
                state: "done",
                session: None,
                note: None,
                evidence: None,
            },
        )
        .unwrap();
        let (after_append, fault) = ack_acts(&store, "room");
        let delta_append = rchar().saturating_sub(b0);
        assert!(fault.is_none());
        assert_eq!(after_append.len(), 3_001);
        assert!(
            delta_append < 32_768,
            "incremental ack append read {delta_append} bytes (expected < 32 KB)"
        );

        // Atomic replace (rotation) invalidates immediately.
        let tmp = ack_path.with_extension("jsonl.tmp");
        std::fs::write(
            &tmp,
            "{\"row\":\"aaaa000011112222\",\"seat\":\"seat-c\",\"state\":\"done\"}\n",
        )
        .unwrap();
        std::fs::rename(&tmp, &ack_path).unwrap();
        let (after_rot, fault) = ack_acts(&store, "room");
        assert!(fault.is_none());
        assert_eq!(after_rot.len(), 1);
        assert_eq!(after_rot[0].get("from").and_then(Value::as_str), Some("seat-c"));

        // Deletion returns empty immediately (no stale cache).
        std::fs::remove_file(&ack_path).unwrap();
        let (after_del, fault) = ack_acts(&store, "room");
        assert!(fault.is_none());
        assert!(after_del.is_empty());

        // Live global census must expose explicit file + byte bounds (never UNBOUNDED).
        let live = census().into_iter().next().expect("chat.pending.ack_tails reading");
        assert_eq!(live.owner, "chat.pending.ack_tails");
        assert_ne!(live.bound_kind, fleetd_infra::heap::UNBOUNDED);
        assert!(live.bound.is_some_and(|b| b > 0), "{live:?}");
        assert!(live.bound_bytes.is_some_and(|b| b > 0), "{live:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_bounded_by_hold_bytes_evicts_lru_and_reports_explicit_census_bounds() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-bytes-bound-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = ChatStore::new(&root, &root);

        // Measure one 200-row room's exact accounted heap size first, then set a tight 2.5-room byte budget.
        let p0 = write_ack_rows(&store, "r0", 200);
        let (acts0, _, _, f0) = ack_state_in(&tails, &store, "r0", false, false);
        assert!(f0.is_none() && acts0.len() == 200);
        let one_room_bytes = tails
            .lock()
            .unwrap()
            .lru
            .peek(&p0)
            .expect("r0 cached")
            .accounted_bytes;
        assert!(one_room_bytes > 50_000, "unexpectedly small accounted_bytes={one_room_bytes}");

        let budget = one_room_bytes * 2 + one_room_bytes / 2;
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 32, "chat.ack_tails_hold_bytes": budget}).to_string(),
        )
        .unwrap();

        // Populate 6 rooms under the 2.5-room byte budget: total must NEVER exceed budget.
        let mut paths = vec![p0];
        for i in 1..6 {
            let room = format!("r{i}");
            paths.push(write_ack_rows(&store, &room, 200));
            let (acts, _, _, fault) = ack_state_in(&tails, &store, &room, false, false);
            assert!(fault.is_none());
            assert_eq!(acts.len(), 200);
            let r = census_in(&tails, 32, budget);
            assert_eq!(r.owner, "chat.pending.ack_tails");
            assert_ne!(r.bound_kind, fleetd_infra::heap::UNBOUNDED);
            assert_eq!(r.bound, Some(32));
            assert_eq!(r.bound_bytes, Some(budget));
            assert!(
                r.bytes.unwrap_or(u64::MAX) <= budget,
                "ack_tails exceeded chat.ack_tails_hold_bytes: {:?} > {budget}",
                r.bytes
            );
            assert!(r.entries <= 2, "expected at most 2 rooms within 2.5x budget, got {}", r.entries);
        }
        // Only the two most recently read rooms (r4, r5) should remain cached; older r0..r3 evicted LRU.
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&paths[4]).is_some() && cache.lru.peek(&paths[5]).is_some());
            assert!(cache.lru.peek(&paths[0]).is_none() && cache.lru.peek(&paths[1]).is_none());
        }

        // An oversized room (> budget) must return 100% of its rows without being cached or evicting hot r4/r5.
        let big_path = write_ack_rows(&store, "giant", 800);
        let (giant_acts, _, _, giant_fault) = ack_state_in(&tails, &store, "giant", false, false);
        assert!(giant_fault.is_none());
        assert_eq!(giant_acts.len(), 800);
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&big_path).is_none(), "oversized room must not be cached");
            assert!(
                cache.lru.peek(&paths[4]).is_some() && cache.lru.peek(&paths[5]).is_some(),
                "oversized room must not evict hot rooms"
            );
            assert!(cache.total_bytes <= budget);
        }

        // Re-reading an evicted cold room (r0) returns 100% of its ack rows (no resurrected unacked rows).
        let (_, r0_map, _, r0_fault) = ack_state_in(&tails, &store, "r0", true, false);
        assert!(r0_fault.is_none());
        assert_eq!(r0_map.len(), 200);
        assert!(r0_map.contains_key("r0-00000000"));
        assert!(r0_map.contains_key("r0-000000c7"));

        // Dynamic rollback to chat.ack_tails_hold_bytes = 0 clears cache immediately while preserving correctness.
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 32, "chat.ack_tails_hold_bytes": 0}).to_string(),
        )
        .unwrap();
        let (r5_acts, _, _, r5_fault) = ack_state_in(&tails, &store, "r5", false, false);
        assert!(r5_fault.is_none());
        assert_eq!(r5_acts.len(), 200);
        let r = census_in(&tails, 32, 0);
        assert_eq!(r.entries, 0);
        assert_eq!(r.bytes, Some(0));
        assert_eq!(r.bound_bytes, Some(0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_idle_ttl_reaps_cold_rooms_and_preserves_ack_correctness() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-ttl-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let cold_path = write_ack_rows(&store, "cold", 50);
        let hot_path = write_ack_rows(&store, "hot", 50);
        assert_eq!(ack_state_in(&tails, &store, "cold", false, false).0.len(), 50);
        assert_eq!(ack_state_in(&tails, &store, "hot", false, false).0.len(), 50);

        // Backdate `cold` past ACK_TAILS_IDLE_TTL (keeping LRU order: cold is oldest, hot is newest).
        {
            let mut cache = tails.lock().unwrap();
            let now = std::time::Instant::now();
            if let Some(old_ts) = now.checked_sub(ACK_TAILS_IDLE_TTL + std::time::Duration::from_secs(60)) {
                let cold_entry = cache
                    .lru
                    .peek(&cold_path)
                    .map(|e| (Arc::clone(&e.snap), e.accounted_bytes))
                    .expect("cold cached");
                let hot_entry = cache
                    .lru
                    .peek(&hot_path)
                    .map(|e| (Arc::clone(&e.snap), e.accounted_bytes))
                    .expect("hot cached");
                *cache = AckTailCache::default();
                cache.lru.insert(
                    cold_path.clone(),
                    AckTailEntry { snap: cold_entry.0, accounted_bytes: cold_entry.1, last_access: old_ts },
                    DEFAULT_ACK_TAILS_MAX,
                );
                cache.total_bytes += cold_entry.1;
                cache.lru.insert(
                    hot_path.clone(),
                    AckTailEntry { snap: hot_entry.0, accounted_bytes: hot_entry.1, last_access: now },
                    DEFAULT_ACK_TAILS_MAX,
                );
                cache.total_bytes += hot_entry.1;
            } else {
                // System uptime < 11 minutes: test evict_expired directly with synthetic future timestamp.
                cache.evict_expired(now + ACK_TAILS_IDLE_TTL + std::time::Duration::from_secs(1), ACK_TAILS_IDLE_TTL);
                assert_eq!(cache.lru.len(), 0);
                assert_eq!(cache.total_bytes, 0);
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
        }

        // Census must reap `cold` non-blockingly while keeping `hot` resident.
        let r = census_in(&tails, DEFAULT_ACK_TAILS_MAX, DEFAULT_ACK_TAILS_HOLD_BYTES);
        assert_eq!(r.entries, 1, "census must reap idle cold room and retain hot room: {r:?}");
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&cold_path).is_none());
            assert!(cache.lru.peek(&hot_path).is_some());
        }

        // Subsequent read on evicted `cold` seamlessly reloads 100% of acks from disk.
        let (_, reloaded_map, _, fault) = ack_state_in(&tails, &store, "cold", true, false);
        assert!(fault.is_none());
        assert_eq!(reloaded_map.len(), 50);
        assert!(reloaded_map.contains_key("cold-00000000"));
        assert!(reloaded_map.contains_key("cold-00000031"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_lazy_by_row_upgrades_and_shrinks_capacity_on_append() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-lazy-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let path = write_ack_rows(&store, "lazy", 100);
        let (acts1, _, _, f1) = ack_state_in(&tails, &store, "lazy", false, false);
        assert!(f1.is_none() && acts1.len() == 100);
        let bytes_without_map = {
            let cache = tails.lock().unwrap();
            let entry = cache.lru.peek(&path).expect("lazy cached");
            assert!(entry.snap.by_row.is_none(), "ack_acts_shared must not eagerly allocate AckMap");
            entry.accounted_bytes
        };

        // First ack_map_shared upgrades cached snapshot in place without losing acts Arc sharing.
        let (_, map1, _, mf1) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(mf1.is_none() && map1.len() == 100);
        let (_, map2, _, mf2) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(mf2.is_none());
        assert!(Arc::ptr_eq(&map1, &map2), "subsequent ack_map_shared must reuse upgraded Arc");
        let bytes_with_map = {
            let cache = tails.lock().unwrap();
            let entry = cache.lru.peek(&path).expect("lazy cached");
            assert!(entry.snap.by_row.is_some());
            entry.accounted_bytes
        };
        assert!(bytes_with_map > bytes_without_map);

        // Appending 1 ack must update both acts and by_row without 2x Vec capacity bloat.
        record(
            &store,
            "lazy",
            &Act {
                seat: "seat-z",
                keys: &["deadbeef0001".to_string()],
                state: "done",
                session: None,
                note: None,
                evidence: None,
            },
        )
        .unwrap();
        let (acts_after, _, _, fa) = ack_state_in(&tails, &store, "lazy", false, false);
        assert!(fa.is_none() && acts_after.len() == 101);
        assert_eq!(acts_after.capacity(), acts_after.len(), "acts Vec must shrink_to_fit after append");
        let (_, map_after, _, fm) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(fm.is_none() && map_after.len() == 101);
        assert!(map_after.contains_key("deadbeef0001"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The owed reader the outbound remedy binds (fleetd-front `outbound`) must not re-run the owed
    /// index's catch-up (room listing + per-room metadata + alias map + changed-room re-read) while
    /// the authority stands unchanged: N owed reads with one [`ProjectionCache`] catch up once, and
    /// the uncached reader catches up on every read.
    #[test]
    fn owed_pairs_cached_catches_up_the_owed_index_once_while_the_authority_stands_unchanged() {
        let rand = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]));
        let root = std::env::temp_dir().join(format!("pending-owed-once-{}-{}", std::process::id(), rand));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&root);
        let view = Pending { store: &store, settings: &settings };

        // One room, one sender row: an `[ACT]` ask from `sender` to `recipient-seat`, stamped 2 h
        // ago, so it reads owed (`chat.owed_ask_after_s` default 1800) and never nears `refresh_at`.
        let ts = crate::store::format_unix_ts(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 7200,
        );
        let row = json!({"id": "123456abcdef", "from": "sender", "ts": ts, "text": "@recipient-seat [ACT] answer me"});
        let path = store.room_path("room");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{row}\n")).unwrap();
        std::fs::write(
            store.chat_dir.join(".roster.json"),
            r#"{"sender": {}, "recipient-seat": {}}"#,
        )
        .unwrap();

        // Settle the room file's mtime/ctime past the 2 s racy window (settled stamps gate the
        // cached projection) by shifting the test clock forward.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let catch_ups = || crate::owedindex::CATCH_UP_CALLS.with(std::cell::Cell::get);
        let n = 8usize;

        // (1) The cached reader: one cold call catches up once; every further read is a hit.
        let cache = ProjectionCache::new();
        let first = view.owed_pairs_cached(&cache, "sender", None);
        let after_first = catch_ups();
        let cached = (0..n).map(|_| view.owed_pairs_cached(&cache, "sender", None)).collect::<Vec<_>>();
        assert_eq!(catch_ups(), after_first, "cached owed reads re-ran catch_up while the authority stood unchanged");
        assert_eq!(after_first, 1, "the first cached owed read must catch up the owed index once");
        assert!(cached.iter().all(|p| *p == first), "cached owed reads must return the same pairs");
        assert_eq!(first.1, None, "the fixture must read without faults");
        assert_eq!(first.0.len(), 1, "one owed pair expected, got {:?}", first.0);
        assert_eq!(first.0.keys().next().map(|k| k.0.clone()), Some("123456abcdef".to_string()));

        // (2) A write past the authority changes the stamp: the next read recomputes (catches up).
        let row2 = json!({"id": "abcdef123456", "from": "sender", "ts": ts, "text": "@recipient-seat [ACT] second"});
        std::fs::write(&path, format!("{row}\n{row2}\n")).unwrap();
        let after_append = catch_ups();
        let grown = view.owed_pairs_cached(&cache, "sender", None);
        assert!(catch_ups() > after_append, "an authority change must recompute the cached projection");
        assert_eq!(grown.0.len(), 2, "the appended row must show, got {:?}", grown.0);
        assert_eq!(grown.1, None);

        // (3) The uncached reader catches up on every read: it is the cost the cache exists to
        // remove (the outbound remedy's `owed` reader used it per clock tick).
        let before = catch_ups();
        let fresh = view.owed_pairs("sender");
        assert!(catch_ups() > before, "the uncached owed reader must re-run catch_up per read");
        assert_eq!(fresh, grown, "both readers must agree on the same pairs");

        let _ = std::fs::remove_dir_all(&root);
    }
}
