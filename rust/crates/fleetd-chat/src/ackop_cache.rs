//! Bounded LRU incremental `(dev, ino)` + byte-offset caches for `owner-words.jsonl` and
//! `owner-words.directives.jsonl` reads inside `ackop`.

use crate::ownerproof::edged;
use crate::render::Row;
use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::heap::{HeapSize, Reading};
use fleetd_infra::ownerwords::{Span, WordIndex};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const CACHE_CAP: usize = 32;
const PROBE_BYTES: usize = 64;

type Stamp = (u64, u64, u64, i128, i128, u32);
const NONE_INTERN: u32 = u32::MAX;

/// own-stamp: holds meta.mode() beside the identity
fn stamp_of(meta: &fs::Metadata) -> Stamp {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode())
}

fn rstr<'a>(m: &'a Row, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

fn rstr_or<'a>(m: &'a Row, k: &str, d: &'a str) -> &'a str {
    rstr(m, k).unwrap_or(d)
}

trait IncrementalFold: Clone + Default + Send + Sync + 'static {
    fn fold_bytes(&mut self, bytes: &[u8]);
    fn approx_bytes(&self) -> u64;
}

#[derive(Clone, Default)]
pub(crate) struct DirectiveActs {
    pub(crate) relays: BTreeMap<String, Row>,
    pub(crate) closed: BTreeSet<String>,
    pub(crate) sessions: BTreeMap<String, String>,
}

impl IncrementalFold for DirectiveActs {
    fn fold_bytes(&mut self, bytes: &[u8]) {
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
            let (act, id) = (rstr_or(&obj, "act", ""), rstr_or(&obj, "id", ""));
            match act {
                "bind" => {
                    let (session, seat) = (rstr_or(&obj, "session", ""), rstr_or(&obj, "seat", ""));
                    if !session.trim().is_empty() && !seat.trim().is_empty() {
                        self.sessions.insert(session.to_string(), seat.to_string());
                    }
                }
                _ if id.is_empty() => continue,
                "relay"
                    if ["source_id", "recipient", "by", "relay_row_id"]
                        .iter()
                        .all(|k| rstr(&obj, k).is_some_and(|v| !v.is_empty())) =>
                {
                    self.relays.entry(id.to_string()).or_insert(obj);
                }
                "close" => {
                    self.closed.insert(id.to_string());
                }
                "reopen" => {
                    self.closed.remove(id);
                }
                _ => {}
            }
        }
    }

    fn approx_bytes(&self) -> u64 {
        let sessions: u64 = self.sessions.iter().map(|(k, v)| (k.capacity() + v.capacity() + 64) as u64).sum();
        let closed: u64 = self.closed.iter().map(|s| (s.capacity() + 32) as u64).sum();
        let relays: u64 = self.relays.keys().map(|k| (k.capacity() + 256) as u64).sum();
        192u64.saturating_add(sessions).saturating_add(closed).saturating_add(relays)
    }
}

fn hash_table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    let cap = map.capacity();
    if cap == 0 {
        return 0;
    }
    let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
    let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
    buckets.saturating_mul(std::mem::size_of::<(K, V)>().saturating_add(1))
}

#[derive(Clone, PartialEq, Eq)]
enum SeatSessionSlots {
    One((u32, u32)),
    Many(Box<[(u32, u32)]>),
}

impl SeatSessionSlots {
    fn push_unique(&mut self, pair: (u32, u32)) {
        match self {
            Self::One(existing) => {
                if *existing == pair {
                    return;
                }
                *self = Self::Many(Box::new([*existing, pair]));
            }
            Self::Many(slice) => {
                if !slice.contains(&pair) {
                    let mut next = Vec::with_capacity(slice.len().saturating_add(1));
                    next.extend_from_slice(slice);
                    next.push(pair);
                    *slice = next.into_boxed_slice();
                }
            }
        }
    }

    fn as_slice(&self) -> &[(u32, u32)] {
        match self {
            Self::One(pair) => std::slice::from_ref(pair),
            Self::Many(slice) => slice,
        }
    }
}

fn intern_str(
    list: &mut Vec<Box<str>>,
    map: &mut HashMap<Box<str>, u32>,
    val: Option<&str>,
) -> u32 {
    let Some(s) = val else {
        return NONE_INTERN;
    };
    if let Some(&id) = map.get(s) {
        return id;
    }
    let Ok(id) = u32::try_from(list.len()) else {
        return NONE_INTERN;
    };
    if id == NONE_INTERN {
        return NONE_INTERN;
    }
    let boxed: Box<str> = s.into();
    list.push(boxed.clone());
    map.insert(boxed, id);
    id
}

#[derive(Clone, Default)]
struct OwnerRecordIndex {
    seats: Vec<Box<str>>,
    seat_ids: HashMap<Box<str>, u32>,
    sessions: Vec<Box<str>>,
    session_ids: HashMap<Box<str>, u32>,
    by_id: BTreeMap<Box<str>, SeatSessionSlots>,
}

impl IncrementalFold for OwnerRecordIndex {
    fn fold_bytes(&mut self, bytes: &[u8]) {
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
            let id = rstr_or(&obj, "id", "");
            let seat_idx = intern_str(
                &mut self.seats,
                &mut self.seat_ids,
                fleetd_infra::ownerwords::sent_to(&obj).or(rstr(&obj, "seat").filter(|s| !s.is_empty())),
            );
            let sess_idx = intern_str(&mut self.sessions, &mut self.session_ids, rstr(&obj, "session"));
            let pair = (seat_idx, sess_idx);
            if let Some(slots) = self.by_id.get_mut(id) {
                slots.push_unique(pair);
            } else {
                self.by_id.insert(id.into(), SeatSessionSlots::One(pair));
            }
        }
    }

    fn approx_bytes(&self) -> u64 {
        let seats_bytes = self.seats.capacity() * std::mem::size_of::<Box<str>>()
            + self.seats.iter().map(|s| s.len()).sum::<usize>()
            + hash_table_bytes(&self.seat_ids)
            + self.seat_ids.keys().map(|k| k.len()).sum::<usize>();
        let sessions_bytes = self.sessions.capacity() * std::mem::size_of::<Box<str>>()
            + self.sessions.iter().map(|s| s.len()).sum::<usize>()
            + hash_table_bytes(&self.session_ids)
            + self.session_ids.keys().map(|k| k.len()).sum::<usize>();
        let slot_fixed =
            std::mem::size_of::<Box<str>>() + std::mem::size_of::<SeatSessionSlots>() + 16;
        let mut total = 64u64;
        for (k, v) in &self.by_id {
            let extra = match v {
                SeatSessionSlots::One(_) => 0,
                SeatSessionSlots::Many(slice) => slice.len() * std::mem::size_of::<(u32, u32)>(),
            };
            total = total.saturating_add((k.len() + slot_fixed + extra) as u64);
        }
        total.saturating_add((seats_bytes + sessions_bytes) as u64)
    }
}

impl OwnerRecordIndex {
    fn query(&self, word: &str, scope: Option<(&str, &DirectiveActs)>) -> BTreeSet<String> {
        if scope.is_none() && self.by_id.contains_key(word) {
            return BTreeSet::from([word.to_string()]);
        }
        let mut matches = BTreeSet::new();
        for (id, pairs) in self.by_id.range::<str, _>((
            std::ops::Bound::Included(word),
            std::ops::Bound::Unbounded,
        )) {
            if !id.starts_with(word) {
                break;
            }
            if let Some((seat, acts)) = scope {
                let hit = pairs.as_slice().iter().any(|&(row_seat, row_session)| {
                    let seat_str = if row_seat != NONE_INTERN {
                        self.seats.get(row_seat as usize).map(std::ops::Deref::deref)
                    } else {
                        None
                    };
                    let owner = seat_str.or_else(|| {
                        if row_session != NONE_INTERN {
                            self.sessions.get(row_session as usize).and_then(|s| {
                                let sess: &str = s;
                                acts.sessions.get(sess).map(String::as_str)
                            })
                        } else {
                            None
                        }
                    });
                    owner.is_some_and(|owner| owner.eq_ignore_ascii_case(seat))
                });
                if !hit {
                    continue;
                }
            }
            matches.insert(id.to_string());
        }
        matches
    }
}

/// One prompt of the owner's record as a quote is matched against it.
pub(crate) struct OwnerPrompt {
    pub(crate) row: crate::ownerrelay::OwnerRow,
    /// When he typed it, in seconds.
    pub(crate) at: Option<i64>,
    /// His own words folded and lowered, what he pasted left out.
    pub(crate) low: String,
}

fn hash_of(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A run of the record's prompts with what they are looked up by.
#[derive(Default)]
struct Part {
    /// The place of its first prompt in the whole record.
    first: usize,
    rows: Vec<Arc<OwnerPrompt>>,
    words: WordIndex,
    /// By id, for a whole one and for the short one a row names.
    ids: BTreeMap<String, Vec<u32>>,
    /// By the hash of its [`edged`] text, for a quote that is his whole prompt.
    whole: HashMap<u64, Vec<u32>>,
    bytes: u64,
}

impl Part {
    fn of(first: usize, rows: Vec<Arc<OwnerPrompt>>) -> Self {
        let mut part = Part { first, ..Part::default() };
        for (n, p) in (0u32..).zip(&rows) {
            part.words.add(n, &p.low);
            part.ids.entry(p.row.id.clone()).or_default().push(n);
            // What he typed in his console is named by its chat row too.
            if p.row.console.is_some() && p.row.place != p.row.id {
                part.ids.entry(p.row.place.clone()).or_default().push(n);
            }
            part.whole.entry(hash_of(&edged(&p.low))).or_default().push(n);
        }
        let text = |p: &Arc<OwnerPrompt>| std::mem::size_of::<OwnerPrompt>() + p.row.text.capacity() + p.low.capacity() + p.row.id.capacity();
        part.bytes = (rows.iter().map(text).sum::<usize>() + part.words.heap_bytes() + part.ids.heap_bytes() + part.whole.heap_bytes()) as u64;
        Part { rows, ..part }
    }

    fn places<'a>(&'a self, held: &'a [u32]) -> impl Iterator<Item = usize> + 'a {
        held.iter().map(|n| self.first + *n as usize)
    }
}

/// The record's prompts, each known by its place in it (crate::ownerproof asks them for every row that quotes him, so a
/// lookup never walks the record). What is appended becomes a part of its own, and parts of like size are joined, so an
/// append costs what it adds and there are never more than a few parts.
#[derive(Clone, Default)]
pub(crate) struct OwnerPrompts {
    parts: Vec<Arc<Part>>,
}

impl OwnerPrompts {
    /// How many prompts the record holds; the newest stand last.
    pub(crate) fn len(&self) -> usize {
        self.parts.last().map_or(0, |p| p.first + p.rows.len())
    }

    pub(crate) fn at(&self, place: usize) -> &OwnerPrompt {
        let part = &self.parts[self.parts.partition_point(|p| p.first <= place) - 1];
        &part.rows[place - part.first]
    }

    /// The prompts whose id, or whose chat row's, starts with `word`.
    pub(crate) fn named(&self, word: &str) -> Vec<usize> {
        let from = |part: &'_ Arc<Part>| -> Vec<usize> {
            part.ids.range::<str, _>((Bound::Included(word), Bound::Unbounded)).take_while(|(id, _)| id.starts_with(word)).flat_map(|(_, held)| part.places(held)).collect()
        };
        self.parts.iter().flat_map(from).collect()
    }

    /// The prompts `span` stands in.
    pub(crate) fn holding(&self, span: &Span) -> Vec<usize> {
        let mut out = Vec::new();
        for part in &self.parts {
            let mut ask = |n: usize| {
                if span.within(&part.rows[n].low).is_some() {
                    out.push(part.first + n);
                }
            };
            match part.words.may_hold(span) {
                Some(held) => held.iter().for_each(|n| ask(*n as usize)),
                None => (0..part.rows.len()).for_each(ask),
            }
        }
        out
    }

    /// The prompts whose whole [`edged`] text can be `text`: one hash, so the caller compares them.
    pub(crate) fn whole(&self, text: &str) -> Vec<usize> {
        self.parts.iter().flat_map(|part| part.places(part.whole.get(&hash_of(text)).map_or(&[], Vec::as_slice))).collect()
    }

    /// The prompts holding `word`, which stands between two spaces.
    pub(crate) fn with_word(&self, word: &str) -> Vec<usize> {
        self.parts.iter().flat_map(|part| part.places(part.words.holding(word))).collect()
    }
}

impl IncrementalFold for OwnerPrompts {
    fn fold_bytes(&mut self, bytes: &[u8]) {
        use fleetd_infra::ownerwords::{fold, lower_in_place, strip_pasted};
        let mut rows = Vec::new();
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
            let Some(row) = crate::ownerrelay::OwnerRow::of(&obj) else { continue };
            let low = lower_in_place(&fold(&strip_pasted(&row.text)));
            rows.push(Arc::new(OwnerPrompt { at: crate::ownerproof::stamp_s(&row.at), low, row }));
        }
        if rows.is_empty() {
            return;
        }
        let mut first = self.parts.last().map_or(0, |p| p.first + p.rows.len());
        while let Some(last) = self.parts.pop_if(|p| p.rows.len() <= rows.len()) {
            first = last.first;
            rows.splice(0..0, last.rows.iter().cloned());
        }
        self.parts.push(Arc::new(Part::of(first, rows)));
    }

    fn approx_bytes(&self) -> u64 {
        self.parts.iter().map(|p| p.bytes).sum()
    }
}

/// The ids standing withdrawn, as `ownerrelay::withdrawn_ids` reads them: `withdraw` adds, `restore` removes, and a line that
/// is neither row nor id leaves UNKNOWN which prompts stand.
#[derive(Clone, Default)]
struct Withdrawn {
    ids: BTreeSet<String>,
    bad: Option<&'static str>,
}

impl IncrementalFold for Withdrawn {
    fn fold_bytes(&mut self, bytes: &[u8]) {
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line) else {
                self.bad = self.bad.or(Some("is corrupt"));
                continue;
            };
            let id = rstr_or(&m, "id", "");
            match rstr(&m, "act") {
                _ if id.is_empty() => self.bad = self.bad.or(Some("has a row with no id")),
                Some("withdraw") => {
                    self.ids.insert(id.to_string());
                }
                Some("restore") => {
                    self.ids.remove(id);
                }
                _ => {}
            }
        }
    }

    fn approx_bytes(&self) -> u64 {
        self.ids.heap_bytes() as u64
    }
}

struct Entry<T> {
    stamp: Stamp,
    parsed_end: u64,
    tail_probe: Vec<u8>,
    base: Arc<T>,
    effective: Arc<T>,
    approx_bytes: u64,
}

type CacheSlot<T> = OnceLock<Mutex<Vec<(PathBuf, Entry<T>)>>>;

static DIRECTIVE_ACTS_CACHE: CacheSlot<DirectiveActs> = OnceLock::new();
static OWNER_INDEX_CACHE: CacheSlot<OwnerRecordIndex> = OnceLock::new();
static OWNER_PROMPTS_CACHE: CacheSlot<OwnerPrompts> = OnceLock::new();
static WITHDRAWN_CACHE: CacheSlot<Withdrawn> = OnceLock::new();

fn evict<T>(slot: &CacheSlot<T>, path: &Path) {
    if let Some(c) = slot.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn lru_put<T>(vec: &mut Vec<(PathBuf, Entry<T>)>, path: PathBuf, entry: Entry<T>) {
    fleetd_infra::filecache::hold_newest(vec, CACHE_CAP, (path, entry), |a, b| a.0 == b.0);
}

fn read_verified_delta(path: &Path, prev_stamp: Stamp, prev_end: u64, prev_probe: &[u8]) -> io::Result<Option<(Stamp, Vec<u8>)>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = open_no_follow(path, &mut opts, true)?;
    let fmeta = fh.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if fmeta.dev() != prev_stamp.0 || fmeta.ino() != prev_stamp.1 || fmeta.len() <= prev_stamp.2 || fmeta.len() < prev_end {
        return Ok(None);
    }
    let probe_len = prev_probe.len();
    let Some(read_start) = prev_end.checked_sub(probe_len as u64) else {
        return Ok(None);
    };
    let delta_total = fmeta.len().saturating_sub(read_start);
    let Ok(need) = usize::try_from(delta_total) else {
        return Ok(None);
    };
    fh.seek(SeekFrom::Start(read_start))?;
    let mut buf = Vec::with_capacity(need);
    (&mut fh).take(delta_total).read_to_end(&mut buf)?;
    if buf.len() != need || &buf[..probe_len] != prev_probe {
        return Ok(None);
    }
    Ok(Some((stamp_of(&fmeta), buf)))
}

fn load_incremental<T: IncrementalFold>(slot: &CacheSlot<T>, path: &Path, missing_ok: bool) -> io::Result<Arc<T>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => {
            evict(slot, path);
            return Ok(Arc::new(T::default()));
        }
        Ok(_) => {
            evict(slot, path);
            let _ = read_regular(path)?;
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        Err(e) => {
            evict(slot, path);
            return Err(e);
        }
    };
    let stamp = stamp_of(&meta);
    let cache = slot.get_or_init(Default::default);
    let append_candidate = {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == path) {
            if held[pos].1.stamp == stamp {
                let ans = Arc::clone(&held[pos].1.effective);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Ok(ans);
            }
            let e = &held[pos].1;
            if e.stamp.0 == stamp.0 && e.stamp.1 == stamp.1 && stamp.2 > e.stamp.2 && e.parsed_end <= stamp.2 {
                Some((e.stamp, e.parsed_end, e.tail_probe.clone(), Arc::clone(&e.base)))
            } else {
                held.remove(pos);
                None
            }
        } else {
            None
        }
    };
    if let Some((prev_stamp, prev_end, prev_probe, prev_base)) = append_candidate {
        match read_verified_delta(path, prev_stamp, prev_end, &prev_probe) {
            Ok(Some((after_stamp, buf))) => {
                let probe_len = prev_probe.len();
                let appended = &buf[probe_len..];
                let delta_end = appended.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
                let base = if delta_end > 0 {
                    let mut next_base = (*prev_base).clone();
                    next_base.fold_bytes(&appended[..delta_end]);
                    Arc::new(next_base)
                } else {
                    prev_base
                };
                let effective = if delta_end < appended.len() {
                    let mut eff = (*base).clone();
                    eff.fold_bytes(&appended[delta_end..]);
                    Arc::new(eff)
                } else {
                    Arc::clone(&base)
                };
                let (new_end, new_probe) = if delta_end > 0 {
                    let consumed = probe_len + delta_end;
                    let keep = PROBE_BYTES.min(consumed);
                    (prev_end + delta_end as u64, buf[consumed - keep..consumed].to_vec())
                } else {
                    (prev_end, prev_probe)
                };
                if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && stamp_of(&m) == after_stamp) {
                    let payload = if Arc::ptr_eq(&base, &effective) {
                        base.approx_bytes()
                    } else {
                        base.approx_bytes().saturating_add(effective.approx_bytes())
                    };
                    let approx = (path.as_os_str().len() as u64 + 192).saturating_add(payload);
                    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                    lru_put(
                        &mut held,
                        path.to_path_buf(),
                        Entry {
                            stamp: after_stamp,
                            parsed_end: new_end,
                            tail_probe: new_probe,
                            base,
                            effective: Arc::clone(&effective),
                            approx_bytes: approx,
                        },
                    );
                }
                return Ok(effective);
            }
            Ok(None) => {
                let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                held.retain(|(p, e)| p != path || e.stamp != prev_stamp);
            }
            Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => {
                evict(slot, path);
                return Ok(Arc::new(T::default()));
            }
            Err(e) => {
                evict(slot, path);
                return Err(e);
            }
        }
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => {
            evict(slot, path);
            return Ok(Arc::new(T::default()));
        }
        Err(e) => {
            evict(slot, path);
            return Err(e);
        }
    };
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    let mut base_val = T::default();
    if end > 0 {
        base_val.fold_bytes(&bytes[..end]);
    }
    let base = Arc::new(base_val);
    let effective = if end < bytes.len() {
        let mut eff = (*base).clone();
        eff.fold_bytes(&bytes[end..]);
        Arc::new(eff)
    } else {
        Arc::clone(&base)
    };
    if let Ok(post) = fs::symlink_metadata(path) {
        if post.file_type().is_file() && stamp_of(&post) == stamp {
            let keep = PROBE_BYTES.min(end);
            let tail_probe = bytes[end - keep..end].to_vec();
            let payload = if Arc::ptr_eq(&base, &effective) {
                base.approx_bytes()
            } else {
                base.approx_bytes().saturating_add(effective.approx_bytes())
            };
            let approx = (path.as_os_str().len() as u64 + 192).saturating_add(payload);
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            lru_put(
                &mut held,
                path.to_path_buf(),
                Entry {
                    stamp,
                    parsed_end: end as u64,
                    tail_probe,
                    base,
                    effective: Arc::clone(&effective),
                    approx_bytes: approx,
                },
            );
        }
    }
    Ok(effective)
}

pub(crate) fn load_directive_acts(path: &Path) -> io::Result<Arc<DirectiveActs>> {
    load_incremental(&DIRECTIVE_ACTS_CACHE, path, true)
}

pub(crate) fn owner_matches(
    record: &Path,
    word: &str,
    scope: Option<(&str, &DirectiveActs)>,
) -> Result<BTreeSet<String>, String> {
    let idx = load_incremental(&OWNER_INDEX_CACHE, record, false)
        .map_err(|e| format!("the owner's record {} does not read: {e}", record.display()))?;
    Ok(idx.query(word, scope))
}

pub(crate) fn owner_prompts(record: &Path) -> Result<Arc<OwnerPrompts>, String> {
    load_incremental(&OWNER_PROMPTS_CACHE, record, false).map_err(|e| format!("the owner's record {} does not read: {e}", record.display()))
}

/// Whether a prompt of `record` stands withdrawn, by its full id or an 8-hex census prefix of one.
pub fn withdrawn(record: &Path) -> Result<impl Fn(&str) -> bool, String> {
    let path = fleetd_infra::ownerwords::withdrawn_path(record);
    let held = load_incremental(&WITHDRAWN_CACHE, &path, true).map_err(|e| format!("the withdrawal sidecar {} does not read: {e}", path.display()))?;
    match held.bad {
        Some(why) => Err(format!("the withdrawal sidecar {} {why}", path.display())),
        None => Ok(move |id: &str| {
            let cited = fleetd_infra::ownerwords::CITED;
            let hex8 = |s: &str| s.len() == cited && s.bytes().all(|b| b.is_ascii_hexdigit());
            held.ids.contains(id)
                || (hex8(id) && held.ids.range::<str, _>((Bound::Included(id), Bound::Unbounded)).next().is_some_and(|w| w.starts_with(id)))
                || id.get(..cited).is_some_and(|p| hex8(p) && held.ids.contains(p))
        }),
    }
}

fn reading<T>(slot: &CacheSlot<T>, name: &'static str, place: &'static str, bound: &'static str) -> Reading {
    let base = Reading::new(name, place, bound).bound(CACHE_CAP);
    match slot.get() {
        Some(m) => base.read(m, |r, held| {
            let bytes: u64 = held.iter().map(|(_, e)| e.approx_bytes).fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => base.entries(0).bytes(0),
    }
}

pub(crate) fn census() -> Vec<Reading> {
    vec![
        reading(&DIRECTIVE_ACTS_CACHE, "chat.ackop.directive_acts", "ackop_cache.rs:DIRECTIVE_ACTS_CACHE", "CACHE_CAP (32) incremental directive sidecar caches"),
        reading(&OWNER_INDEX_CACHE, "chat.ackop.owner_record_index", "ackop_cache.rs:OWNER_INDEX_CACHE", "CACHE_CAP (32) incremental owner-words prefix indexes"),
        reading(&OWNER_PROMPTS_CACHE, "chat.ownerproof.prompts", "ackop_cache.rs:OWNER_PROMPTS_CACHE", "CACHE_CAP (32) incremental owner-words prompts"),
        reading(&WITHDRAWN_CACHE, "chat.ownerproof.withdrawn", "ackop_cache.rs:WITHDRAWN_CACHE", "CACHE_CAP (32) incremental withdrawal sidecars"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    /// A private message from his console is closed by its short id at the seat he sent it to.
    #[test]
    fn a_console_message_is_found_at_the_seat_he_sent_it_to() {
        let root = std::env::temp_dir().join(format!("g5-ackop-sent-to-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let record = root.join("owner-words.jsonl");
        let row = |id: &str, device: &str, to: Option<&str>| json!({"id": id, "seat": null, "session": null, "to": to, "speaker_by": "console", "device": device, "text": "x"}).to_string() + "\n";
        fs::write(&record, [row("aaaaaa-1", "device", Some("Seat-A")), row("bbbbbb-1", "hub", Some("seat-a")), row("cccccc-1", "device", None)].concat()).unwrap();
        let at = |id: &str, seat: &str| owner_matches(&record, id, Some((seat, &DirectiveActs::default()))).unwrap().len();
        let found = [at("aaaaaa", "seat-a"), at("aaaaaa", "seat-b"), at("bbbbbb", "seat-a"), at("cccccc", "seat-a")];
        let _ = fs::remove_dir_all(&root);
        assert_eq!(found, [1, 0, 0, 0]);
    }

    #[test]
    fn g2_ackop_owner_record_and_directives_incremental_cache() {
        let root = std::env::temp_dir().join(format!("g5-g2-ackop-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let record = root.join("owner-words.jsonl");
        let sidecar = root.join("owner-words.directives.jsonl");
        let pad = "p".repeat(450);
        {
            let mut rf = fs::File::create(&record).unwrap();
            for i in 0..2000 {
                writeln!(
                    rf,
                    "{}",
                    json!({"id": format!("aaaa{i:04}"), "seat": "seat-1", "session": "sess-1", "text": pad})
                )
                .unwrap();
            }
            let mut sf = fs::File::create(&sidecar).unwrap();
            for i in 0..2500 {
                writeln!(
                    sf,
                    "{}",
                    json!({"act": "bind", "at": "2026-12-14T00:00:00Z", "seat": format!("s-{i:04}"), "session": format!("sess-{i:04}")})
                )
                .unwrap();
            }
        }
        let rec_len = fs::metadata(&record).unwrap().len();
        let sid_len = fs::metadata(&sidecar).unwrap().len();
        assert!(rec_len > 900_000 && sid_len > 200_000);

        let acts0 = load_directive_acts(&sidecar).unwrap();
        assert_eq!(acts0.sessions.get("sess-0001").map(String::as_str), Some("s-0001"));
        let m0 = owner_matches(&record, "aaaa0001", None).unwrap();
        assert_eq!(m0, BTreeSet::from(["aaaa0001".to_string()]));

        // At rest: 5 repeat reads of both must read 0 file bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let acts = load_directive_acts(&sidecar).unwrap();
            assert_eq!(acts.sessions.get("sess-0001").map(String::as_str), Some("s-0001"));
            let m = owner_matches(&record, "aaaa1999", Some(("seat-1", &acts))).unwrap();
            assert_eq!(m, BTreeSet::from(["aaaa1999".to_string()]));
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest ackop caches must read 0 file bytes, got {rest_rchar}");

        // Append 1 row to each: must read only O(delta).
        {
            let mut sf = OpenOptions::new().append(true).open(&sidecar).unwrap();
            writeln!(sf, "{}", json!({"act": "bind", "at": "2026-12-14T00:01:00Z", "seat": "seat-new", "session": "sess-new"})).unwrap();
            let mut rf = OpenOptions::new().append(true).open(&record).unwrap();
            writeln!(rf, "{}", json!({"id": "deadbeef", "session": "sess-new", "text": "hello"})).unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let acts1 = load_directive_acts(&sidecar).unwrap();
        let m1 = owner_matches(&record, "deadbe", Some(("seat-new", &acts1))).unwrap();
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(acts1.sessions.get("sess-new").map(String::as_str), Some("seat-new"));
        assert_eq!(m1, BTreeSet::from(["deadbeef".to_string()]));
        assert!(
            append_rchar < 16 << 10,
            "incremental append in ackop must read < 16 KiB, got {append_rchar}"
        );

        // Truncate/replace + symlink fail-closed.
        let rep = root.join("rec.tmp");
        fs::write(&rep, format!("{}\n", json!({"id": "cafebabe", "seat": "seat-1", "text": "new"}))).unwrap();
        fs::rename(&rep, &record).unwrap();
        assert_eq!(owner_matches(&record, "aaaa0001", None).unwrap(), BTreeSet::new());
        assert_eq!(owner_matches(&record, "cafebabe", None).unwrap(), BTreeSet::from(["cafebabe".to_string()]));

        let link = root.join("link.jsonl");
        std::os::unix::fs::symlink(&record, &link).unwrap();
        assert!(owner_matches(&link, "cafebabe", None).is_err());
        assert!(load_directive_acts(&link).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    /// However the record grew, a lookup by its index names the prompts a walk over all of them would.
    #[test]
    fn a_lookup_names_what_a_walk_over_the_record_names() {
        const WORDS: [&str; 7] = ["water", "the", "beds", "at", "noon,", "shed", "again"];
        let text = |n: usize| (0..3 + n % 9).map(|k| WORDS[(n * 5 + k * k + n / 7) % WORDS.len()]).collect::<Vec<_>>().join(" ");
        let mut prompts = OwnerPrompts::default();
        for n in 0..300 {
            let line = json!({"id": format!("{:02x}ab{n}", n % 40), "at": "2026-12-14T00:00:00Z", "text": text(n)}).to_string() + "\n";
            prompts.fold_bytes(line.as_bytes());
        }
        assert!(prompts.parts.len() <= 9, "{} parts for 300 appends", prompts.parts.len());
        let walk = |keep: &dyn Fn(&OwnerPrompt) -> bool| (0..300).filter(|n| keep(prompts.at(*n))).collect::<Vec<_>>();
        for quote in ["water", "ter at the a", "beds shed at at shed", "beds ... again the", "noon, sh", "no such words here", "again the ... no such"] {
            let span = Span::of(quote);
            assert_eq!(prompts.holding(&span), walk(&|p| span.within(&p.low).is_some()), "{quote}");
        }
        assert!(!prompts.holding(&Span::of("beds shed at at shed")).is_empty(), "the words do meet");
        let mut named = prompts.named("0aab");
        named.sort_unstable();
        assert_eq!(named, walk(&|p| p.row.id.starts_with("0aab")));
        assert_eq!(prompts.with_word("noon,"), walk(&|p| p.low.split(' ').any(|w| w == "noon,")));
        for n in [0, 17, 299] {
            assert_eq!(prompts.whole(&edged(&text(n))), walk(&|p| edged(&p.low) == edged(&text(n))));
        }
    }

    #[test]
    fn compact_owner_index_dedups_base_effective_and_interns_seat_sessions() {
        assert_eq!(std::mem::size_of::<SeatSessionSlots>(), 16);

        let root = std::env::temp_dir().join(format!(
            "g5-ackop-compact-unit-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let record = root.join("owner-words.jsonl");
        let sidecar = root.join("owner-words.directives.jsonl");

        {
            let mut rf = fs::File::create(&record).unwrap();
            for i in 0..2000usize {
                let seat = format!("seat-{:02}", i % 10);
                let session = format!("sess-{:02}", i % 25);
                writeln!(
                    rf,
                    "{}",
                    json!({"id": format!("ow{i:06x}"), "seat": seat, "session": session, "text": "body"})
                )
                .unwrap();
            }
            // Same ID appearing twice with distinct (seat, session) pairs exercises Many variant.
            writeln!(
                rf,
                "{}",
                json!({"id": "multi001", "seat": "seat-01", "session": "sess-01"})
            )
            .unwrap();
            writeln!(
                rf,
                "{}",
                json!({"id": "multi001", "session": "sess-bound"})
            )
            .unwrap();

            let mut sf = fs::File::create(&sidecar).unwrap();
            writeln!(
                sf,
                "{}",
                json!({"act": "bind", "seat": "seat-bound", "session": "sess-bound"})
            )
            .unwrap();
        }

        let acts = load_directive_acts(&sidecar).unwrap();
        assert_eq!(
            owner_matches(&record, "multi001", Some(("seat-01", &acts))).unwrap(),
            BTreeSet::from(["multi001".to_string()])
        );
        assert_eq!(
            owner_matches(&record, "multi001", Some(("seat-bound", &acts))).unwrap(),
            BTreeSet::from(["multi001".to_string()])
        );
        assert_eq!(
            owner_matches(&record, "multi001", Some(("seat-other", &acts))).unwrap(),
            BTreeSet::new()
        );

        // Verify base and effective share the same Arc (zero 2x duplication) and footprint is compact.
        let (shared_arc, approx_bytes) = {
            let held = OWNER_INDEX_CACHE.get().expect("cache init").lock().unwrap();
            let (_, entry) = held.iter().find(|(p, _)| p == &record).expect("record cached");
            (Arc::ptr_eq(&entry.base, &entry.effective), entry.approx_bytes)
        };
        assert!(shared_arc, "newline-terminated file must share base and effective Arc");
        // Previously ~371 B/row (~742 KB for 2000 rows); now << 100 B/row (~130 KB).
        let bytes_per_row = approx_bytes / 2001;
        assert!(
            bytes_per_row < 100,
            "expected compact owner_record_index < 100 B/row (was ~371 B/row), got {bytes_per_row} B/row ({approx_bytes} B)"
        );

        // Unterminated trailing partial line overlays cleanly without corrupting base.
        {
            let mut rf = OpenOptions::new().append(true).open(&record).unwrap();
            write!(
                rf,
                "{}",
                json!({"id": "partial99", "seat": "seat-02", "session": "sess-02"})
            )
            .unwrap();
        }
        assert_eq!(
            owner_matches(&record, "partial9", Some(("seat-02", &acts))).unwrap(),
            BTreeSet::from(["partial99".to_string()])
        );
        let shared_with_partial = {
            let held = OWNER_INDEX_CACHE.get().expect("cache init").lock().unwrap();
            let (_, entry) = held.iter().find(|(p, _)| p == &record).expect("record cached");
            Arc::ptr_eq(&entry.base, &entry.effective)
        };
        assert!(!shared_with_partial, "unterminated tail must keep distinct effective overlay");

        evict(&OWNER_INDEX_CACHE, &record);
        evict(&DIRECTIVE_ACTS_CACHE, &sidecar);
        let _ = fs::remove_dir_all(&root);
    }
}
