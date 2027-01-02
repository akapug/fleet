//! Family rules evidence and the conversation shared with the Code Mode dot.
use super::*;
use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};

const TRANSCRIPT_RULES_CACHE_MAX: usize = 1024;
const PACKED_RULES_CACHE_MAX: usize = 256;
const PACKED_STREAM_LINE_CAP: usize = 256 << 10;
const PACKED_STREAM_OVERLAP: usize = 192;
const PACKED_STREAM_MAX_IDS: usize = 2048;
const TRANSCRIPT_RULES_STEPS: [u64; 3] = [1 << 20, 4 << 20, 16 << 20];
const TRANSCRIPT_RULES_MAX_BYTES: u64 = 16 << 20;
const TRANSCRIPT_RULES_MARK_BYTES: usize = 256;
const DEVIN_TALK_MAX_NODES: usize = 4096;
const DEVIN_RULES_CACHE_MAX: usize = 64;

// Keep the tick on the entry: it is part of the settled transcript handover format.
trait Ticked { fn tick_mut(&mut self) -> &mut u64; }

struct TickLru<K, V, const MAX: usize> {
    tick: u64,
    entries: HashMap<K, V>,
}

impl<K, V, const MAX: usize> Default for TickLru<K, V, MAX> {
    fn default() -> Self { Self { tick: 0, entries: HashMap::new() } }
}

impl<K: Clone + Eq + Hash, V: Ticked, const MAX: usize> TickLru<K, V, MAX> {
    // Peeking at a possible append cursor is not a hit until the scanner validates it.
    fn hit<Q: Eq + Hash + ?Sized>(&mut self, key: &Q, valid: impl FnOnce(&V) -> bool) -> Option<&V>
    where K: Borrow<Q> {
        let entry = self.entries.get_mut(key).filter(|e| valid(e))?;
        self.tick = self.tick.wrapping_add(1);
        *entry.tick_mut() = self.tick;
        Some(entry)
    }

    fn insert(&mut self, key: K, mut entry: V) {
        if self.entries.len() >= MAX && !self.entries.contains_key(&key) {
            let oldest = self.entries.iter_mut().map(|(k, v)| (k, *v.tick_mut()))
                .min_by_key(|(_, tick)| *tick).map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                self.entries.remove(&key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        *entry.tick_mut() = self.tick;
        self.entries.insert(key, entry);
    }
}

pub(super) fn evict_transcript_path(path: &Path) {
    if let Some(lock) = TRANSCRIPT_RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).entries.retain(|(p, _), _| p != path);
    }
    if let Some(lock) = PLAIN_RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).entries.remove(path);
    }
}

/// The dot of a seat with Code Mode set: what its conversation's newest own call says. A call from before the program
/// started says nothing about this one.
pub(super) fn code_mode_talk(talk: Option<&Result<TranscriptRulesHit, String>>, started_at: Option<f64>, now: f64) -> Value {
    let hit = match talk {
        Some(Ok(hit)) => hit,
        Some(Err(why)) => return dot_obj("unknown", format!("transcript unreadable: {why}"), None),
        None => return dot_obj("unknown", "no readable transcript for this seat", None),
    };
    match hit.call.filter(|c| started_at.is_none_or(|at| c.at >= at)) {
        // Just started: nothing to judge, and not a fault that keeps it from being ready.
        None => dot_obj("n/a", "no call seen since its start", None),
        Some(c) if c.repl => dot_obj("trusted", format!("used {} ago", crate::render::ago_words(age_since(now, c.at))), None),
        Some(_) => dot_obj("disagree", "Code Mode is set, this conversation does not use it", None),
    }
}

/// The newest call the main conversation made itself: whether it was a Code Mode script's (or the wait on one), and when.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct OwnCall {
    repl: bool,
    at: f64,
}

/// The newest [`OwnCall`] in these transcript lines. Calls a script makes inside (ids `repl_`), side chains and virtual
/// rows are not the conversation's own; the resume notice that pins a session off counts as an ordinary call.
fn newest_own_call(bytes: &[u8]) -> Option<OwnCall> {
    bytes.rsplit(|&b| b == b'\n').find_map(|line| {
        let text = std::str::from_utf8(line).ok()?;
        if !text.contains("\"tool_use\"") && !text.contains(transcript::CODE_MODE_OFF_NOTE) {
            return None;
        }
        let row: Value = serde_json::from_str(text).ok()?;
        if ["isSidechain", "isVirtual"].iter().any(|k| row.get(*k) == Some(&Value::Bool(true))) {
            return None;
        }
        let repl = match row.get("type").and_then(Value::as_str)? {
            "system" if row.get("content").and_then(Value::as_str).is_some_and(|c| c.contains(transcript::CODE_MODE_OFF_NOTE)) => false,
            "assistant" => {
                let call = row.pointer("/message/content")?.as_array()?.iter().rev().find(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && !b.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with("repl_"))
                })?;
                let name = call.get("name").and_then(Value::as_str)?;
                name == "Poll" || name == "GetTask" || transcript::REPL_TOOLS.contains(&name)
            }
            _ => return None,
        };
        let at = UtcTimestamp::parse_iso_utc(row.get("timestamp")?.as_str()?)?.as_unix_f64();
        Some(OwnCall { repl, at })
    })
}

#[derive(Clone, Debug)]
pub(super) struct ExpectedRule {
    pub(super) id: String,
    pub(super) pin_ts: Option<f64>,
}

/// When the rule was written. The store keeps no time of a later `store pin`, and `last_updated` moves at every edit, so
/// it would excuse an old rule that is really missing. `stated_ts` is never later than the pin.
pub(super) fn rule_pin_ts(e: &fleetd_store::store_model::StoreEntry) -> Option<f64> {
    let ts = fleetd_store::store_model::recency(&e.stated_ts);
    (ts > 0.0).then_some(ts)
}

fn seat_started_at(rec: &Map<String, Value>) -> Option<f64> {
    field_epoch_s(rec, &["started_at", "ts"]).filter(|&t| t > 0.0)
}

/// Partition `expected` into `(found, owed_total, newer_excluded, held_back)` against `found_mask`, `held_mask` and the agent's last start-or-compaction timestamp `seat_since`.
fn summarize_rules(expected: &[ExpectedRule], found_mask: &[bool], held_mask: &[bool], seat_since: Option<f64>) -> (usize, usize, usize, usize) {
    let mut found = 0usize;
    let mut owed = 0usize;
    let mut newer = 0usize;
    let mut held_back = 0usize;
    for (i, rule) in expected.iter().enumerate() {
        if found_mask.get(i).copied().unwrap_or(false) {
            found += 1;
            owed += 1;
        } else if held_mask.get(i).copied().unwrap_or(false) {
            held_back += 1;
        } else if let (Some(since), Some(pin_ts)) = (seat_since, rule.pin_ts) {
            if pin_ts > since {
                newer += 1;
            } else {
                owed += 1;
            }
        } else {
            owed += 1;
        }
    }
    (found, owed, newer, held_back)
}

fn format_rules_reading(found: usize, total: usize, place: &str, newer: usize, held_back: usize) -> String {
    let mut reading = if newer > 0 {
        format!("{found} of {total} rules {place} (+{newer} new, comes at its next start)")
    } else {
        format!("{found} of {total} rules {place}")
    };
    if held_back > 0 {
        reading.push_str(&format!(" (+{held_back} did not fit the rule budget)"));
    }
    reading
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct TranscriptRulesHit {
    pub(super) found: usize,
    found_mask: Vec<bool>,
    /// A rule Fleet's rule budget held back is named in the conversation ("[fleet pinned] ... did NOT fit ...
    /// and were NOT delivered: TYPE:ID"), so it is not missing at the agent: not found yet not owed. Kept beside
    /// `found_mask` and emptied where it is, at a compaction. Not `#[serde(default)]`: an older reader's kept hit
    /// carries no such field, and a missing field reads as none held back, so the version bump makes those hit
    /// entries stale and they are re-read (the reader is RULES_READER).
    held_mask: Vec<bool>,
    pub(super) after_compaction: bool,
    compact_at: Option<f64>,
    pub(super) over_window: bool,
    mtime_s: Option<f64>,
    call: Option<OwnCall>,
}

#[derive(Clone)]
struct IncrementalRulesCursor {
    offset: u64,
    head_mark: Vec<u8>,
    tail_mark: Vec<u8>,
    found_mask: Vec<bool>,
    held_mask: Vec<bool>,
    after_compaction: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<OwnCall>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TranscriptRulesEntry {
    tick: u64,
    stamp: Option<FileStamp>,
    dev: u64,
    ino: u64,
    #[serde(skip)]
    inc: Option<IncrementalRulesCursor>,
    hit: TranscriptRulesHit,
}

impl Ticked for TranscriptRulesEntry { fn tick_mut(&mut self) -> &mut u64 { &mut self.tick } }
type TranscriptRulesCache = TickLru<(PathBuf, u64), TranscriptRulesEntry, TRANSCRIPT_RULES_CACHE_MAX>;
static TRANSCRIPT_RULES_CACHE: OnceLock<Mutex<TranscriptRulesCache>> = OnceLock::new();

fn transcript_rules_cache() -> &'static Mutex<TranscriptRulesCache> {
    TRANSCRIPT_RULES_CACHE.get_or_init(Default::default)
}

fn read_mark_at(file: &mut fs::File, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn extract_held_back_ids(text: &str) -> Vec<String> {
    const ALARM: &str = "and were NOT delivered:";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(rel) = rest.find(ALARM) {
        let after = &rest[rel + ALARM.len()..];
        // The alarm names the shown ids, then a ` (+N more)` cap tail, then ` — gloss ...`. Only the shown (named) ids
        // are held back; the unnamed tail stays owed. Cut the gloss and the cap tail, then read each `TYPE:ID` token.
        let names = after.split(" — gloss").next().unwrap_or(after);
        let names = names.split(" (+").next().unwrap_or(names);
        let names = names.trim_start();
        for part in names.split(',') {
            let token = part.trim();
            if let Some((_, id)) = token.split_once(':') {
                let id = id.trim();
                if is_standard_rule_id(id) {
                    out.push(id.to_owned());
                }
            }
        }
        rest = after;
    }
    out
}

fn scan_chunk_into_masks(chunk: &[u8], expected: &[String], found: &mut [bool], held: &mut [bool]) {
    if chunk.is_empty() || (found.iter().all(|&b| b) && held.iter().all(|&b| b)) {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    for (slot, id) in found.iter_mut().zip(expected.iter()) {
        if !*slot && has_injected_rule_id(&text, id) {
            *slot = true;
        }
    }
    if held.iter().any(|&b| !b) {
        let held_ids = extract_held_back_ids(&text);
        for (slot, id) in held.iter_mut().zip(expected.iter()) {
            if !*slot && held_ids.iter().any(|h| h == id) {
                *slot = true;
            }
        }
    }
}

fn store_transcript_rules_entry(key: (PathBuf, u64), entry: TranscriptRulesEntry) {
    if let Ok(mut c) = transcript_rules_cache().lock() {
        c.insert(key, entry);
    }
}

fn ids_hash(ids: &[String]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for id in ids {
        for &b in id.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn has_injected_rule_id(text: &str, id: &str) -> bool {
    let needle = format!("{id}:");
    let mut off = 0usize;
    while let Some(rel) = text[off..].find(&needle) {
        let pos = off + rel;
        let win_start = pos.saturating_sub(32);
        let mut start = win_start;
        while start < pos && !text.is_char_boundary(start) {
            start += 1;
        }
        let prefix = &text[start..pos];
        let trimmed = prefix.trim_end_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_digit() || c == '.');
        let matched = ["PREMISE", "MOVE", "PRIOR", "LEXICON", "REF"].iter().any(|tag| {
            trimmed.strip_suffix(tag).is_some_and(|before| {
                before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_uppercase() && c != '_')
            })
        });
        if matched {
            return true;
        }
        off = pos + needle.len();
    }
    false
}

fn find_last_compact_boundary(bytes: &[u8]) -> Option<(usize, Option<f64>)> {
    let mut search_end = bytes.len();
    while search_end > 0 {
        let pos = bytes[..search_end]
            .windows(b"compact_boundary".len())
            .rposition(|w| w == b"compact_boundary")?;
        let line_start = bytes[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = bytes[pos..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| pos + i);
        let line = &bytes[line_start..line_end];
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
            if let Some(at) = transcript::compact_boundary(&obj) {
                return Some((line_end.min(bytes.len()), at));
            }
        }
        search_end = line_start;
    }
    None
}

pub(super) fn resolve_seat_transcript(rec: &Map<String, Value>, session: &str, user_home: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = non_empty(rec, "transcript") {
        let path = PathBuf::from(p);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            return Some(path);
        }
    }
    if session.is_empty() || !transcript::session_id(session) {
        return None;
    }
    if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
        if crate::seat_culture::vendor_cli_word(rec) == Some("agy") {
            let home = crate::seat_culture::effective_home(rec, user_home)?;
            let p = home
                .join(".gemini/antigravity-cli/brain")
                .join(session)
                .join(".system_generated/logs/transcript.jsonl");
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
                return Some(p);
            }
        }
        return None;
    }
    let ch = non_empty(rec, "config_home")?;
    if let Some(cwd) = non_empty_any(rec, &["worktree", "cwd"]) {
        if let Some((p, _)) = transcript::in_folder(&claude_project(ch, cwd), session) {
            return Some(p);
        }
    }
    transcript::newest_transcript(ch, session)
}

#[derive(Clone)]
struct PackedRulesEntry {
    tick: u64,
    stamp: FileStamp,
    cut: bool,
    after_compaction: bool,
    compact_at: Option<f64>,
    found_ids: BTreeSet<String>,
    held_ids: BTreeSet<String>,
    mtime_s: Option<f64>,
}

impl Ticked for PackedRulesEntry { fn tick_mut(&mut self) -> &mut u64 { &mut self.tick } }
type PackedRulesCache = TickLru<PathBuf, PackedRulesEntry, PACKED_RULES_CACHE_MAX>;
static PACKED_RULES_CACHE: OnceLock<Mutex<PackedRulesCache>> = OnceLock::new();

fn packed_rules_cache() -> &'static Mutex<PackedRulesCache> {
    PACKED_RULES_CACHE.get_or_init(Default::default)
}

fn is_standard_rule_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn extract_injected_rule_ids(text: &str, mut on_id: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    for tag in ["PREMISE", "MOVE", "PRIOR", "LEXICON", "REF"] {
        let mut off = 0usize;
        while let Some(rel) = text[off..].find(tag) {
            let pos = off + rel;
            let preceded_ok = pos == 0 || !(bytes[pos - 1].is_ascii_uppercase() || bytes[pos - 1] == b'_');
            let mut p = pos + tag.len();
            if preceded_ok {
                let max_prefix = (p + 32).min(bytes.len());
                while p < max_prefix && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                // Optional numeric weight (e.g. `PRIOR 0.90 id:`), only skipped when followed by whitespace.
                let num_start = p;
                while p < max_prefix && (bytes[p].is_ascii_digit() || bytes[p] == b'.') {
                    p += 1;
                }
                if p > num_start && p < max_prefix && bytes[p].is_ascii_whitespace() {
                    while p < max_prefix && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                } else {
                    p = num_start;
                }
                let id_start = p;
                let max_id = (id_start + 128).min(bytes.len());
                while p < max_id && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b'_' | b'.')) {
                    p += 1;
                }
                if p > id_start && bytes.get(p) == Some(&b':') {
                    on_id(&text[id_start..p]);
                }
            }
            off = pos + tag.len();
        }
    }
}

/// Stream a packed (`.jsonl.zst`) transcript without allocating a 16 MiB tail buffer or populating
/// `PACKED_TAIL_CACHE`, retaining only the set of injected rule IDs present after the newest
/// `compact_boundary` inside the final `TRANSCRIPT_RULES_MAX_BYTES` window.
fn scan_packed_transcript_ids(path: &Path) -> Result<(bool, bool, Option<f64>, BTreeSet<String>, BTreeSet<String>), String> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut line_oversized = false;
    let mut last_cb_end: Option<(u64, Option<f64>)> = None;
    let mut rule_offsets: HashMap<String, u64> = HashMap::new();
    let mut held_offsets: HashMap<String, u64> = HashMap::new();

    let scan_ids = |raw: &[u8], end_off: u64, offsets: &mut HashMap<String, u64>, held_offsets: &mut HashMap<String, u64>| {
        let text = String::from_utf8_lossy(raw);
        extract_injected_rule_ids(&text, |id| {
            if let Some(slot) = offsets.get_mut(id) {
                if end_off > *slot {
                    *slot = end_off;
                }
            } else {
                if offsets.len() >= PACKED_STREAM_MAX_IDS {
                    let keep_after = end_off.saturating_sub(TRANSCRIPT_RULES_MAX_BYTES);
                    offsets.retain(|_, off| *off >= keep_after);
                    if offsets.len() >= PACKED_STREAM_MAX_IDS {
                        if let Some(oldest) = offsets.iter().min_by_key(|(_, off)| **off).map(|(k, _)| k.clone()) {
                            offsets.remove(&oldest);
                        }
                    }
                }
                offsets.insert(id.to_owned(), end_off);
            }
        });
        let held = extract_held_back_ids(&text);
        for id in held {
            match held_offsets.get_mut(&id) {
                Some(slot) => {
                    if end_off > *slot {
                        *slot = end_off;
                    }
                }
                None => {
                    held_offsets.insert(id, end_off);
                }
            }
        }
    };

    let finish_line = |buf: &mut Vec<u8>,
                       oversized: &mut bool,
                       line_end: u64,
                       last_cb: &mut Option<(u64, Option<f64>)>,
                       offsets: &mut HashMap<String, u64>,
                       held_offsets: &mut HashMap<String, u64>| {
        if !buf.is_empty() {
            if !*oversized && buf.windows(b"compact_boundary".len()).any(|w| w == b"compact_boundary") {
                if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(buf) {
                    if let Some(at) = transcript::compact_boundary(&obj) {
                        *last_cb = Some((line_end, at));
                    }
                }
            }
            scan_ids(buf, line_end, offsets, held_offsets);
            buf.clear();
        }
        *oversized = false;
    };

    let total_len = transcript::stream_chunks(path, |chunk_off, chunk| {
        let mut cursor = 0usize;
        while cursor < chunk.len() {
            if let Some(rel_nl) = chunk[cursor..].iter().position(|&b| b == b'\n') {
                let seg = &chunk[cursor..cursor + rel_nl];
                let line_end = chunk_off + (cursor + rel_nl) as u64;
                if line_buf.len().saturating_add(seg.len()) <= PACKED_STREAM_LINE_CAP {
                    line_buf.extend_from_slice(seg);
                    finish_line(&mut line_buf, &mut line_oversized, line_end, &mut last_cb_end, &mut rule_offsets, &mut held_offsets);
                } else {
                    line_oversized = true;
                    line_buf.extend_from_slice(&seg[..seg.len().min(PACKED_STREAM_LINE_CAP.saturating_sub(line_buf.len()))]);
                    scan_ids(&line_buf, line_end, &mut rule_offsets, &mut held_offsets);
                    scan_ids(seg, line_end, &mut rule_offsets, &mut held_offsets);
                    line_buf.clear();
                    line_oversized = false;
                }
                cursor += rel_nl + 1;
            } else {
                let seg = &chunk[cursor..];
                if line_buf.len().saturating_add(seg.len()) <= PACKED_STREAM_LINE_CAP {
                    line_buf.extend_from_slice(seg);
                } else {
                    let flush_end = chunk_off + chunk.len() as u64;
                    line_oversized = true;
                    scan_ids(&line_buf, flush_end, &mut rule_offsets, &mut held_offsets);
                    let carry = line_buf.len().min(PACKED_STREAM_OVERLAP);
                    let mut next = Vec::with_capacity(carry + seg.len().min(PACKED_STREAM_LINE_CAP));
                    next.extend_from_slice(&line_buf[line_buf.len() - carry..]);
                    next.extend_from_slice(seg);
                    if next.len() > PACKED_STREAM_LINE_CAP {
                        scan_ids(&next, flush_end, &mut rule_offsets, &mut held_offsets);
                        let keep = next.len().min(PACKED_STREAM_OVERLAP);
                        line_buf.clear();
                        line_buf.extend_from_slice(&next[next.len() - keep..]);
                    } else {
                        line_buf = next;
                    }
                }
                break;
            }
        }
    })
    .map_err(|e| e.to_string())?;

    if !line_buf.is_empty() {
        finish_line(&mut line_buf, &mut line_oversized, total_len, &mut last_cb_end, &mut rule_offsets, &mut held_offsets);
    }

    let cut = total_len > TRANSCRIPT_RULES_MAX_BYTES;
    let window_start = total_len.saturating_sub(TRANSCRIPT_RULES_MAX_BYTES);
    let (after_compaction, compact_at, cutoff) = match last_cb_end {
        Some((off, at)) if off >= window_start => (true, at, off),
        _ => (false, None, window_start),
    };
    let found_ids: BTreeSet<String> = rule_offsets
        .into_iter()
        .filter(|(_, off)| *off >= cutoff)
        .map(|(id, _)| id)
        .collect();
    let held_ids: BTreeSet<String> = held_offsets
        .into_iter()
        .filter(|(_, off)| *off >= cutoff)
        .map(|(id, _)| id)
        .collect();
    Ok((cut, after_compaction, compact_at, found_ids, held_ids))
}

#[derive(Clone)]
struct PlainRulesEntry {
    tick: u64,
    stamp: Option<FileStamp>,
    dev: u64,
    ino: u64,
    can_inc: bool,
    offset: u64,
    head_mark: Vec<u8>,
    tail_mark: Vec<u8>,
    found_ids: BTreeSet<String>,
    held_ids: BTreeSet<String>,
    after_compaction: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<OwnCall>,
    trailing_resets: bool,
    trailing_ids: BTreeSet<String>,
    trailing_held: BTreeSet<String>,
    view_after_compaction: bool,
    view_compact_at: Option<f64>,
    view_cut: bool,
    view_call: Option<OwnCall>,
    mtime_s: Option<f64>,
}

impl Ticked for PlainRulesEntry { fn tick_mut(&mut self) -> &mut u64 { &mut self.tick } }
type PlainRulesCache = TickLru<PathBuf, PlainRulesEntry, TRANSCRIPT_RULES_CACHE_MAX>;
static PLAIN_RULES_CACHE: OnceLock<Mutex<PlainRulesCache>> = OnceLock::new();

fn plain_rules_cache() -> &'static Mutex<PlainRulesCache> {
    PLAIN_RULES_CACHE.get_or_init(Default::default)
}

fn store_plain_rules_entry(path: PathBuf, entry: PlainRulesEntry, state_root: Option<&Path>) {
    let can_inc = entry.can_inc;
    let offset = entry.offset;
    let payload = can_inc.then(|| plain_ckpt_payload(&entry));
    let mut cursor_moved = true;
    if let Ok(mut c) = plain_rules_cache().lock() {
        cursor_moved = c.entries.get(&path).is_none_or(|old| plain_cursor_moved(old, &entry));
        c.insert(path.clone(), entry);
    }
    // The on-disk cursor is written only when the append state moved: a delta of zero bytes proves
    // nothing new, so the checkpoint keeps its bytes (and its mtime) instead of rewriting per look.
    if can_inc && cursor_moved {
        if let (Some(root), Some(payload)) = (state_root, payload) {
            save_plain_rules_ckpt(root, &path, offset, &payload);
        }
    }
}

/// Never beside the transcript: that folder is Claude Code's, and a file made in it moves its mtime, which the
/// session index reads as "read every copy in here again".
pub(super) fn plain_rules_ckpt_path(state_root: &Path, path: &Path) -> PathBuf {
    let name = fleetd_infra::crypto::sha256_hex(path.as_os_str().as_encoded_bytes());
    state_root.join("plain-rules").join(format!("{name}.ckpt"))
}

/// Remove checkpoints not rewritten for 7 days (their transcript is gone or idle), at most once an hour.
// writes: fleet's own
fn sweep_plain_rules_ckpts(dir: &Path) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = now_s() as u64;
    if now < NEXT.load(Ordering::Relaxed) {
        return;
    }
    NEXT.store(now + 3600, Ordering::Relaxed);
    for file in fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = file.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age.as_secs() > 7 * 86_400) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// The persisted half of [`PlainRulesEntry`]: everything the append-delta gate and the id sets need,
/// minus the per-process tick, the settled stamp (re-proven live on resume) and the view-layer fields the
/// next delta recomputes. `call` flattens to `(repl, at)` for serde.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PlainRulesCkpt {
    v: u32,
    dev: u64,
    ino: u64,
    offset: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    found: Vec<String>,
    held: Vec<String>,
    after: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<(bool, f64)>,
}

fn plain_ckpt_payload(entry: &PlainRulesEntry) -> Vec<u8> {
    let ck = PlainRulesCkpt {
        v: 2,
        dev: entry.dev,
        ino: entry.ino,
        offset: entry.offset,
        head: entry.head_mark.clone(),
        tail: entry.tail_mark.clone(),
        found: entry.found_ids.iter().cloned().collect(),
        held: entry.held_ids.iter().cloned().collect(),
        after: entry.after_compaction,
        compact_at: entry.compact_at,
        cut: entry.cut,
        call: entry.call.map(|c| (c.repl, c.at)),
    };
    serde_json::to_vec(&ck).unwrap_or_default()
}

/// Whether the append cursor `new` would hand the next front differs from `old`'s — the fields the
/// checkpoint carries. A delta of zero bytes moves none of them.
fn plain_cursor_moved(old: &PlainRulesEntry, new: &PlainRulesEntry) -> bool {
    old.offset != new.offset
        || old.head_mark != new.head_mark
        || old.tail_mark != new.tail_mark
        || old.found_ids != new.found_ids
        || old.held_ids != new.held_ids
        || old.after_compaction != new.after_compaction
        || old.compact_at != new.compact_at
        || old.cut != new.cut
        || old.call != new.call
}

/// Write `payload` as `path`'s scan checkpoint through the one atomic private checkpoint port, one cursor
/// naming the file's device, inode, length and times. Best-effort is the caller's policy: a checkpoint
/// that cannot be written costs the next front a whole window read, never a wrong one.
fn save_plain_rules_ckpt(state_root: &Path, path: &Path, offset: u64, payload: &[u8]) {
    let Some(stamp) = FileStamp::of_file(path) else { return };
    let cursor = fleetd_infra::checkpoint::Cursor {
        path: path.to_string_lossy().into_owned(),
        identity: vec![
            stamp.dev as i64,
            stamp.ino as i64,
            stamp.len as i64,
            stamp.mtime,
            stamp.mtime_nsec,
            stamp.ctime,
            stamp.ctime_nsec,
        ],
        offset,
        sha256: None,
    };
    let kept = plain_rules_ckpt_path(state_root, path);
    let Some(dir) = kept.parent() else { return };
    if fleetd_infra::fs::create_private_dirs(dir).is_err() {
        return;
    }
    sweep_plain_rules_ckpts(dir);
    let _ = fleetd_infra::checkpoint::save(&kept, "console.roster.plain_rules", &[cursor], payload);
}

/// `path`'s checkpoint cursor when it still names this file — same device and inode, no shorter than the
/// offset it folded to — as the entry to resume from. Anything else is no checkpoint and the scan reads
/// the window whole, never a wrong state; the incremental gate re-proves the byte marks before any delta
/// is read, so a stale or planted checkpoint can only cost a full scan, never a wrong answer.
fn plain_rules_ckpt_entry(state_root: &Path, path: &Path) -> Option<PlainRulesEntry> {
    const MAX_PAYLOAD: u64 = 1 << 20;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let (dev, ino, flen) = (meta.dev(), meta.ino(), meta.len());
    let cp = fleetd_infra::checkpoint::load(&plain_rules_ckpt_path(state_root, path)).ok()?;
    if cp.payload.len() as u64 > MAX_PAYLOAD {
        return None;
    }
    let cursor = cp.cursors.iter().find(|c| c.path == path.to_string_lossy().as_ref())?;
    if cursor.identity.len() < 2 || cursor.identity[0] != dev as i64 || cursor.identity[1] != ino as i64 {
        return None;
    }
    let ck: PlainRulesCkpt = serde_json::from_slice(&cp.payload).ok()?;
    if ck.v != 2 || ck.dev != dev || ck.ino != ino || ck.offset != cursor.offset || flen < ck.offset {
        return None;
    }
    let call = ck.call.map(|(repl, at)| OwnCall { repl, at });
    Some(PlainRulesEntry {
        tick: 0,
        stamp: None,
        dev,
        ino,
        can_inc: true,
        offset: ck.offset,
        head_mark: ck.head,
        tail_mark: ck.tail,
        found_ids: ck.found.into_iter().collect(),
        held_ids: ck.held.into_iter().collect(),
        after_compaction: ck.after,
        compact_at: ck.compact_at,
        cut: ck.cut,
        call,
        trailing_resets: false,
        trailing_ids: BTreeSet::new(),
        trailing_held: BTreeSet::new(),
        view_after_compaction: ck.after,
        view_compact_at: ck.compact_at,
        view_cut: ck.cut,
        view_call: call,
        mtime_s: None,
    })
}

fn extract_ids_into_set(chunk: &[u8], ids: &mut BTreeSet<String>, saturated: &mut bool) {
    if chunk.is_empty() || *saturated {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    extract_injected_rule_ids(&text, |id| {
        if *saturated || ids.contains(id) {
            return;
        }
        if ids.len() >= PACKED_STREAM_MAX_IDS {
            *saturated = true;
            return;
        }
        ids.insert(id.to_owned());
    });
}

fn extract_held_into_set(chunk: &[u8], held: &mut BTreeSet<String>) {
    if chunk.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    for id in extract_held_back_ids(&text) {
        held.insert(id);
    }
}

fn mask_expected_in_plain(entry: &PlainRulesEntry, expected: &[String]) -> Vec<bool> {
    if entry.trailing_resets {
        expected.iter().map(|id| entry.trailing_ids.contains(id.as_str())).collect()
    } else {
        expected
            .iter()
            .map(|id| entry.found_ids.contains(id.as_str()) || entry.trailing_ids.contains(id.as_str()))
            .collect()
    }
}

fn held_expected_in_plain(entry: &PlainRulesEntry, expected: &[String]) -> Vec<bool> {
    if entry.trailing_resets {
        expected.iter().map(|id| entry.trailing_held.contains(id.as_str())).collect()
    } else {
        expected
            .iter()
            .map(|id| entry.held_ids.contains(id.as_str()) || entry.trailing_held.contains(id.as_str()))
            .collect()
    }
}

struct PlainDisjointScan {
    dev: u64,
    ino: u64,
    can_inc: bool,
    safe_end: u64,
    head_mark: Option<Vec<u8>>,
    tail_mark: Option<Vec<u8>>,
    comm_after: bool,
    comm_compact_at: Option<f64>,
    comm_cut: bool,
    comm_call: Option<OwnCall>,
    comm_ids: BTreeSet<String>,
    comm_held: BTreeSet<String>,
    comm_mask: Vec<bool>,
    comm_held_mask: Vec<bool>,
    saturated: bool,
    trailing_resets: bool,
    trailing_ids: BTreeSet<String>,
    trailing_held: BTreeSet<String>,
    trailing_mask: Vec<bool>,
    trailing_held_mask: Vec<bool>,
    view_after: bool,
    view_compact_at: Option<f64>,
    view_cut: bool,
    view_call: Option<OwnCall>,
}

/// Read a plain transcript in disjoint reverse chunks (`1 MiB`, then `3 MiB`, then `12 MiB`) so a
/// cold scan reads at most `min(file_len, 16 MiB)` instead of re-reading overlapping `1+4+16 MiB` tails.
fn scan_plain_disjoint_reverse(
    path: &Path,
    is_jsonl: bool,
    expected: &[String],
    collect_ids: bool,
) -> Result<PlainDisjointScan, String> {
    let mut file = open_read(path).map_err(|e| e.to_string())?;
    let fmeta = file.metadata().map_err(|e| e.to_string())?;
    let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
    if flen == 0 {
        return Ok(PlainDisjointScan {
            dev,
            ino,
            can_inc: is_jsonl,
            safe_end: 0,
            head_mark: Some(Vec::new()),
            tail_mark: Some(Vec::new()),
            comm_after: false,
            comm_compact_at: None,
            comm_cut: false,
            comm_call: None,
            comm_ids: BTreeSet::new(),
            comm_held: BTreeSet::new(),
            comm_mask: vec![false; expected.len()],
            comm_held_mask: vec![false; expected.len()],
            saturated: false,
            trailing_resets: false,
            trailing_ids: BTreeSet::new(),
            trailing_held: BTreeSet::new(),
            trailing_mask: vec![false; expected.len()],
            trailing_held_mask: vec![false; expected.len()],
            view_after: false,
            view_compact_at: None,
            view_cut: false,
            view_call: None,
        });
    }

    let mut have_start = flen;
    let mut carry_head: Vec<u8> = Vec::new();
    let mut file_head: Vec<u8> = Vec::new();
    let mut safe_end = 0u64;
    let mut can_inc = is_jsonl;
    let mut tail_mark: Option<Vec<u8>> = None;
    let mut comm_after = false;
    let mut comm_compact_at: Option<f64> = None;
    let mut comm_call: Option<OwnCall> = None;
    let mut comm_ids = BTreeSet::new();
    let mut comm_held = BTreeSet::new();
    let mut comm_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };
    let mut comm_held_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };
    let mut saturated = false;
    let mut trailing_resets = false;
    let mut trailing_after = false;
    let mut trailing_compact_at: Option<f64> = None;
    let mut trailing_call: Option<OwnCall> = None;
    let mut trailing_ids = BTreeSet::new();
    let mut trailing_held = BTreeSet::new();
    let mut trailing_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };
    let mut trailing_held_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };

    for (step_idx, &step) in TRANSCRIPT_RULES_STEPS.iter().enumerate() {
        let chunk_start = flen.saturating_sub(step);
        let chunk_end = have_start;
        if chunk_start >= chunk_end {
            break;
        }
        if chunk_start > 0 {
            file.seek(SeekFrom::Start(chunk_start)).map_err(|e| e.to_string())?;
        } else {
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        }
        let to_read = chunk_end.saturating_sub(chunk_start);
        let mut buf = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0) + carry_head.len());
        (&file).take(to_read).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed_range(&file, chunk_start, buf.len() as u64);
        }
        if chunk_start == 0 {
            let keep = buf.len().min(TRANSCRIPT_RULES_MARK_BYTES);
            file_head = buf[..keep].to_vec();
        }
        if !carry_head.is_empty() {
            buf.extend_from_slice(&carry_head);
            carry_head.clear();
        }

        let complete_end = if step_idx == 0 && is_jsonl {
            let last_nl = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            if chunk_start > 0 && last_nl == 0 {
                can_inc = false;
                buf.len()
            } else {
                safe_end = chunk_start.saturating_add(last_nl as u64);
                let trailing = &buf[last_nl..];
                if !trailing.is_empty() {
                    let t_slice = if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                        trailing_resets = true;
                        trailing_after = true;
                        trailing_compact_at = cb_at;
                        &trailing[cb_rel..]
                    } else {
                        trailing
                    };
                    if collect_ids {
                        extract_ids_into_set(t_slice, &mut trailing_ids, &mut saturated);
                        extract_held_into_set(t_slice, &mut trailing_held);
                    } else {
                        scan_chunk_into_masks(t_slice, expected, &mut trailing_mask, &mut trailing_held_mask);
                    }
                    trailing_call = newest_own_call(trailing);
                }
                let tlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                if last_nl >= tlen {
                    tail_mark = Some(buf[last_nl - tlen..last_nl].to_vec());
                }
                last_nl
            }
        } else {
            if step_idx == 0 {
                can_inc = false;
            }
            buf.len()
        };

        let complete_part = &buf[..complete_end];
        let has_older = chunk_start > 0 && step_idx + 1 < TRANSCRIPT_RULES_STEPS.len();
        let body = if has_older {
            if let Some(first_nl) = complete_part.iter().position(|&b| b == b'\n') {
                if first_nl < PACKED_STREAM_LINE_CAP {
                    carry_head = complete_part[..first_nl + 1].to_vec();
                    &complete_part[first_nl + 1..]
                } else {
                    carry_head = complete_part[..complete_part.len().min(PACKED_STREAM_OVERLAP)].to_vec();
                    complete_part
                }
            } else {
                carry_head = complete_part[..complete_part.len().min(PACKED_STREAM_OVERLAP)].to_vec();
                complete_part
            }
        } else {
            complete_part
        };

        if !comm_after {
            let scan_slice = if is_jsonl {
                if let Some((cb_off, cb_at)) = find_last_compact_boundary(body) {
                    comm_after = true;
                    comm_compact_at = cb_at;
                    &body[cb_off..]
                } else {
                    body
                }
            } else {
                body
            };
            if collect_ids {
                extract_ids_into_set(scan_slice, &mut comm_ids, &mut saturated);
                extract_held_into_set(scan_slice, &mut comm_held);
            } else {
                scan_chunk_into_masks(scan_slice, expected, &mut comm_mask, &mut comm_held_mask);
            }
        }
        if comm_call.is_none() {
            comm_call = newest_own_call(body);
        }

        have_start = chunk_start;
        let was_cut = chunk_start > 0;
        let have_cb = comm_after || trailing_after;
        let have_call = comm_call.is_some() || trailing_call.is_some();
        if !was_cut || (have_cb && have_call) {
            if !comm_after && !carry_head.is_empty() {
                if collect_ids {
                    extract_ids_into_set(&carry_head, &mut comm_ids, &mut saturated);
                    extract_held_into_set(&carry_head, &mut comm_held);
                } else {
                    scan_chunk_into_masks(&carry_head, expected, &mut comm_mask, &mut comm_held_mask);
                }
            }
            break;
        }
    }

    let cut = have_start > 0;
    let comm_cut = cut && !comm_after;
    let view_after = trailing_after || comm_after;
    let view_compact_at = if trailing_after { trailing_compact_at } else { comm_compact_at };
    let view_cut = if trailing_resets { false } else { comm_cut };
    let view_call = trailing_call.or(comm_call);

    let (head_mark, tail_mark) = if can_inc {
        let hlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
        let head = if file_head.len() >= hlen {
            Some(file_head[..hlen].to_vec())
        } else {
            read_mark_at(&mut file, 0, hlen).ok()
        };
        let tail = match tail_mark {
            Some(t) => Some(t),
            None => {
                let tlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                read_mark_at(&mut file, safe_end.saturating_sub(tlen as u64), tlen).ok()
            }
        };
        (head, tail)
    } else {
        (None, None)
    };

    Ok(PlainDisjointScan {
        dev,
        ino,
        can_inc: can_inc && head_mark.is_some() && tail_mark.is_some(),
        safe_end,
        head_mark,
        tail_mark,
        comm_after,
        comm_compact_at,
        comm_cut,
        comm_call,
        comm_ids,
        comm_held,
        comm_mask,
        comm_held_mask,
        saturated,
        trailing_resets,
        trailing_ids,
        trailing_held,
        trailing_mask,
        trailing_held_mask,
        view_after,
        view_compact_at,
        view_cut,
        view_call,
    })
}

#[cfg(test)]
pub(super) fn scan_transcript_rules(path: &Path, expected: &[String]) -> Result<TranscriptRulesHit, String> {
    scan_transcript_rules_kept(path, expected, None)
}

/// `state_root` is where a plain transcript's cursor is kept across fronts; with none, none is kept.
pub(super) fn scan_transcript_rules_kept(path: &Path, expected: &[String], state_root: Option<&Path>) -> Result<TranscriptRulesHit, String> {
    let stamp = settled_file_stamp(path);
    let key_hash = ids_hash(expected);
    let key = (path.to_path_buf(), key_hash);
    if let Some(st) = stamp {
        if let Ok(mut c) = transcript_rules_cache().lock() {
            if let Some(entry) = c.hit(&key, |e| e.stamp == Some(st)) {
                return Ok(entry.hit.clone());
            }
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err("transcript is not a regular file".into());
    }
    let mtime_s = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    let packed = transcript::is_packed(path);
    let is_jsonl = packed || path.extension().and_then(|s| s.to_str()) == Some("jsonl");

    // Streaming rule-set-independent fast path for packed (`.jsonl.zst`) transcripts: never allocates
    // 16 MiB or pins 4 MiB windows in `PACKED_TAIL_CACHE`, and reuses extracted IDs across rule-set changes.
    if packed && expected.iter().all(|id| is_standard_rule_id(id)) {
        if let Some(st) = stamp {
            if let Ok(mut c) = packed_rules_cache().lock() {
                if let Some(entry) = c.hit(path, |e| e.stamp == st) {
                    let found_mask: Vec<bool> = expected.iter().map(|id| entry.found_ids.contains(id.as_str())).collect();
                    let held_mask: Vec<bool> = expected.iter().map(|id| entry.held_ids.contains(id.as_str())).collect();
                    let found = found_mask.iter().filter(|&&b| b).count();
                    let hit = TranscriptRulesHit {
                        found,
                        found_mask,
                        held_mask,
                        after_compaction: entry.after_compaction,
                        compact_at: entry.compact_at,
                        over_window: entry.cut && !entry.after_compaction && found == 0,
                        mtime_s: entry.mtime_s,
                        // A packed conversation is over: its calls say nothing about an agent at work.
                        call: None,
                    };
                    return Ok(hit);
                }
            }
        }
        let (cut, after_compaction, compact_at, found_ids, held_ids) = scan_packed_transcript_ids(path)?;
        let found_mask: Vec<bool> = expected.iter().map(|id| found_ids.contains(id.as_str())).collect();
        let held_mask: Vec<bool> = expected.iter().map(|id| held_ids.contains(id.as_str())).collect();
        let found = found_mask.iter().filter(|&&b| b).count();
        let hit = TranscriptRulesHit {
            found,
            found_mask,
            held_mask,
            after_compaction,
            compact_at,
            over_window: cut && !after_compaction && found == 0,
            mtime_s,
            call: None,
        };
        if let Some(st) = stamp.filter(|st| settled_file_stamp(path) == Some(*st)) {
            if let Ok(mut c) = packed_rules_cache().lock() {
                c.insert(
                    path.to_path_buf(),
                    PackedRulesEntry { tick: 0, stamp: st, cut, after_compaction, compact_at, found_ids, held_ids, mtime_s },
                );
            }
            store_transcript_rules_entry(
                key,
                TranscriptRulesEntry {
                    tick: 0,
                    stamp: Some(st),
                    dev: meta.dev(),
                    ino: meta.ino(),
                    inc: None,
                    hit: hit.clone(),
                },
            );
        }
        return Ok(hit);
    }

    let standard_ids = expected.iter().all(|id| is_standard_rule_id(id));

    // Rule-set-independent fast path (settled + incremental append) for plain `.jsonl` transcripts:
    // adding or removing an always-on rule reuses the extracted IDs without re-reading the file.
    if !packed && is_jsonl && standard_ids {
        let cached = plain_rules_cache().lock().ok().and_then(|mut c| c.hit(path, |_| true).cloned());
        let prev = cached.or_else(|| plain_rules_ckpt_entry(state_root?, path));
        if let Some(prev) = prev {
            if let Some(st) = stamp {
                if prev.stamp == Some(st) {
                    let found_mask = mask_expected_in_plain(&prev, expected);
                    let held_mask = held_expected_in_plain(&prev, expected);
                    let found = found_mask.iter().filter(|&&b| b).count();
                    let hit = TranscriptRulesHit {
                        found,
                        found_mask,
                        held_mask,
                        after_compaction: prev.view_after_compaction,
                        compact_at: prev.view_compact_at,
                        over_window: prev.view_cut && !prev.view_after_compaction && found == 0,
                        mtime_s: prev.mtime_s,
                        call: prev.view_call,
                    };
                    store_transcript_rules_entry(
                        key,
                        TranscriptRulesEntry {
                            tick: 0,
                            stamp: Some(st),
                            dev: prev.dev,
                            ino: prev.ino,
                            inc: None,
                            hit: hit.clone(),
                        },
                    );
                    return Ok(hit);
                }
            }
            if prev.can_inc {
                let mut file = open_read(path).map_err(|e| e.to_string())?;
                let fmeta = file.metadata().map_err(|e| e.to_string())?;
                let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
                if dev == prev.dev
                    && ino == prev.ino
                    && flen >= prev.offset
                    && flen.saturating_sub(prev.offset) <= TRANSCRIPT_RULES_MAX_BYTES
                {
                    let head_ok = read_mark_at(&mut file, 0, prev.head_mark.len())
                        .ok()
                        .is_some_and(|b| b == prev.head_mark);
                    let tail_start = prev.offset.saturating_sub(prev.tail_mark.len() as u64);
                    let tail_ok = head_ok
                        && read_mark_at(&mut file, tail_start, prev.tail_mark.len())
                            .ok()
                            .is_some_and(|b| b == prev.tail_mark);
                    if tail_ok {
                        let to_read = flen.saturating_sub(prev.offset);
                        let mut delta = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
                        if to_read > 0 {
                            file.seek(SeekFrom::Start(prev.offset)).map_err(|e| e.to_string())?;
                            (&file).take(to_read).read_to_end(&mut delta).map_err(|e| e.to_string())?;
                        }
                        let complete_end = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                        let complete = &delta[..complete_end];
                        let trailing = &delta[complete_end..];

                        let mut comm_ids = prev.found_ids;
                        let mut comm_held = prev.held_ids;
                        let mut comm_after = prev.after_compaction;
                        let mut comm_compact_at = prev.compact_at;
                        let mut comm_cut = prev.cut;
                        let mut saturated = false;
                        if let Some((cb_rel, cb_at)) = find_last_compact_boundary(complete) {
                            comm_ids.clear();
                            comm_held.clear();
                            comm_after = true;
                            comm_compact_at = cb_at;
                            comm_cut = false;
                            extract_ids_into_set(&complete[cb_rel..], &mut comm_ids, &mut saturated);
                            extract_held_into_set(&complete[cb_rel..], &mut comm_held);
                        } else {
                            extract_ids_into_set(complete, &mut comm_ids, &mut saturated);
                            extract_held_into_set(complete, &mut comm_held);
                        }

                        let mut trailing_resets = false;
                        let mut trailing_ids = BTreeSet::new();
                        let mut trailing_held = BTreeSet::new();
                        let mut view_after = comm_after;
                        let mut view_compact_at = comm_compact_at;
                        let mut view_cut = comm_cut;
                        if !trailing.is_empty() {
                            if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                                trailing_resets = true;
                                view_after = true;
                                view_compact_at = cb_at;
                                view_cut = false;
                                extract_ids_into_set(&trailing[cb_rel..], &mut trailing_ids, &mut saturated);
                                extract_held_into_set(&trailing[cb_rel..], &mut trailing_held);
                            } else {
                                extract_ids_into_set(trailing, &mut trailing_ids, &mut saturated);
                                extract_held_into_set(trailing, &mut trailing_held);
                            }
                        }

                        if !saturated {
                            let comm_call = newest_own_call(complete).or(prev.call);
                            let view_call = newest_own_call(trailing).or(comm_call);
                            let new_offset = prev.offset.saturating_add(complete_end as u64);
                            let new_head = if prev.head_mark.len() == TRANSCRIPT_RULES_MARK_BYTES {
                                prev.head_mark
                            } else {
                                let hlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                                read_mark_at(&mut file, 0, hlen).unwrap_or_default()
                            };
                            let new_tail = if complete_end == 0 {
                                prev.tail_mark
                            } else if complete_end >= TRANSCRIPT_RULES_MARK_BYTES {
                                complete[complete_end - TRANSCRIPT_RULES_MARK_BYTES..complete_end].to_vec()
                            } else {
                                let tlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                                read_mark_at(&mut file, new_offset.saturating_sub(tlen as u64), tlen).unwrap_or_default()
                            };
                            let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
                            let entry = PlainRulesEntry {
                                tick: 0,
                                stamp: verified_stamp,
                                dev,
                                ino,
                                can_inc: true,
                                offset: new_offset,
                                head_mark: new_head,
                                tail_mark: new_tail,
                                found_ids: comm_ids,
                                held_ids: comm_held,
                                after_compaction: comm_after,
                                compact_at: comm_compact_at,
                                cut: comm_cut,
                                call: comm_call,
                                trailing_resets,
                                trailing_ids,
                                trailing_held,
                                view_after_compaction: view_after,
                                view_compact_at,
                                view_cut,
                                view_call,
                                mtime_s,
                            };
                            let found_mask = mask_expected_in_plain(&entry, expected);
                            let held_mask = held_expected_in_plain(&entry, expected);
                            let found = found_mask.iter().filter(|&&b| b).count();
                            let hit = TranscriptRulesHit {
                                found,
                                found_mask,
                                held_mask,
                                after_compaction: view_after,
                                compact_at: view_compact_at,
                                over_window: view_cut && !view_after && found == 0,
                                mtime_s,
                                call: view_call,
                            };
                            store_plain_rules_entry(path.to_path_buf(), entry, state_root);
                            if verified_stamp.is_some() {
                                store_transcript_rules_entry(
                                    key,
                                    TranscriptRulesEntry {
                                        tick: 0,
                                        stamp: verified_stamp,
                                        dev,
                                        ino,
                                        inc: None,
                                        hit: hit.clone(),
                                    },
                                );
                            }
                            return Ok(hit);
                        }
                    }
                }
            }
        }
    }

    // Incremental append-delta fast path for plain `.jsonl` transcripts with non-standard rule IDs.
    if !packed && is_jsonl && !standard_ids {
        let cached = transcript_rules_cache()
            .lock()
            .ok()
            .and_then(|c| c.entries.get(&key).cloned());
        if let Some(prev) = cached {
            if let Some(inc) = prev.inc.filter(|ic| ic.found_mask.len() == expected.len()) {
                let mut file = open_read(path).map_err(|e| e.to_string())?;
                let fmeta = file.metadata().map_err(|e| e.to_string())?;
                let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
                if dev == prev.dev
                    && ino == prev.ino
                    && flen >= inc.offset
                    && flen.saturating_sub(inc.offset) <= TRANSCRIPT_RULES_MAX_BYTES
                {
                    let head_ok = read_mark_at(&mut file, 0, inc.head_mark.len())
                        .ok()
                        .is_some_and(|b| b == inc.head_mark);
                    let tail_start = inc.offset.saturating_sub(inc.tail_mark.len() as u64);
                    let tail_ok = head_ok
                        && read_mark_at(&mut file, tail_start, inc.tail_mark.len())
                            .ok()
                            .is_some_and(|b| b == inc.tail_mark);
                    if tail_ok {
                        let to_read = flen.saturating_sub(inc.offset);
                        let mut delta = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
                        if to_read > 0 {
                            file.seek(SeekFrom::Start(inc.offset)).map_err(|e| e.to_string())?;
                            (&file).take(to_read).read_to_end(&mut delta).map_err(|e| e.to_string())?;
                        }
                        let complete_end = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                        let complete = &delta[..complete_end];
                        let trailing = &delta[complete_end..];

                        let mut comm_mask = inc.found_mask;
                        let mut comm_held = inc.held_mask;
                        let mut comm_after = inc.after_compaction;
                        let mut comm_compact_at = inc.compact_at;
                        let mut comm_cut = inc.cut;
                        if let Some((cb_rel, cb_at)) = find_last_compact_boundary(complete) {
                            comm_mask.fill(false);
                            comm_held.fill(false);
                            comm_after = true;
                            comm_compact_at = cb_at;
                            comm_cut = false;
                            scan_chunk_into_masks(&complete[cb_rel..], expected, &mut comm_mask, &mut comm_held);
                        } else {
                            scan_chunk_into_masks(complete, expected, &mut comm_mask, &mut comm_held);
                        }

                        let mut view_mask = comm_mask.clone();
                        let mut view_held = comm_held.clone();
                        let mut view_after = comm_after;
                        let mut view_compact_at = comm_compact_at;
                        let mut view_cut = comm_cut;
                        if !trailing.is_empty() {
                            if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                                view_mask.fill(false);
                                view_held.fill(false);
                                view_after = true;
                                view_compact_at = cb_at;
                                view_cut = false;
                                scan_chunk_into_masks(&trailing[cb_rel..], expected, &mut view_mask, &mut view_held);
                            } else {
                                scan_chunk_into_masks(trailing, expected, &mut view_mask, &mut view_held);
                            }
                        }

                        let found = view_mask.iter().filter(|&&b| b).count();
                        let comm_call = newest_own_call(complete).or(inc.call);
                        let hit = TranscriptRulesHit {
                            call: newest_own_call(trailing).or(comm_call),
                            found,
                            found_mask: view_mask,
                            held_mask: view_held,
                            after_compaction: view_after,
                            compact_at: view_compact_at,
                            over_window: view_cut && !view_after && found == 0,
                            mtime_s,
                        };
                        let new_offset = inc.offset.saturating_add(complete_end as u64);
                        let new_head = if inc.head_mark.len() == TRANSCRIPT_RULES_MARK_BYTES {
                            inc.head_mark
                        } else {
                            let hlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                            read_mark_at(&mut file, 0, hlen).unwrap_or_default()
                        };
                        let new_tail = if complete_end == 0 {
                            inc.tail_mark
                        } else if complete_end >= TRANSCRIPT_RULES_MARK_BYTES {
                            complete[complete_end - TRANSCRIPT_RULES_MARK_BYTES..complete_end].to_vec()
                        } else {
                            let tlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                            read_mark_at(&mut file, new_offset.saturating_sub(tlen as u64), tlen).unwrap_or_default()
                        };
                        let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
                        store_transcript_rules_entry(
                            key,
                            TranscriptRulesEntry {
                                tick: 0,
                                stamp: verified_stamp,
                                dev,
                                ino,
                                inc: Some(IncrementalRulesCursor {
                                    offset: new_offset,
                                    head_mark: new_head,
                                    tail_mark: new_tail,
                                    found_mask: comm_mask,
                                    held_mask: comm_held,
                                    after_compaction: comm_after,
                                    compact_at: comm_compact_at,
                                    cut: comm_cut,
                                    call: comm_call,
                                }),
                                hit: hit.clone(),
                            },
                        );
                        return Ok(hit);
                    }
                }
            }
        }
    }

    if !packed {
        let mut scan = scan_plain_disjoint_reverse(path, is_jsonl, expected, is_jsonl && standard_ids)?;
        if is_jsonl && standard_ids && scan.saturated {
            scan = scan_plain_disjoint_reverse(path, is_jsonl, expected, false)?;
        }
        let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
        if is_jsonl && standard_ids && !scan.saturated {
            let entry = PlainRulesEntry {
                tick: 0,
                stamp: verified_stamp,
                dev: scan.dev,
                ino: scan.ino,
                can_inc: scan.can_inc,
                offset: scan.safe_end,
                head_mark: scan.head_mark.unwrap_or_default(),
                tail_mark: scan.tail_mark.unwrap_or_default(),
                found_ids: scan.comm_ids,
                held_ids: scan.comm_held,
                after_compaction: scan.comm_after,
                compact_at: scan.comm_compact_at,
                cut: scan.comm_cut,
                call: scan.comm_call,
                trailing_resets: scan.trailing_resets,
                trailing_ids: scan.trailing_ids,
                trailing_held: scan.trailing_held,
                view_after_compaction: scan.view_after,
                view_compact_at: scan.view_compact_at,
                view_cut: scan.view_cut,
                view_call: scan.view_call,
                mtime_s,
            };
            let found_mask = mask_expected_in_plain(&entry, expected);
            let held_mask = held_expected_in_plain(&entry, expected);
            let found = found_mask.iter().filter(|&&b| b).count();
            let hit = TranscriptRulesHit {
                found,
                found_mask,
                held_mask,
                after_compaction: scan.view_after,
                compact_at: scan.view_compact_at,
                over_window: scan.view_cut && !scan.view_after && found == 0,
                mtime_s,
                call: scan.view_call,
            };
            if verified_stamp.is_some() || entry.can_inc {
                store_plain_rules_entry(path.to_path_buf(), entry, state_root);
            }
            if verified_stamp.is_some() {
                store_transcript_rules_entry(
                    key,
                    TranscriptRulesEntry {
                        tick: 0,
                        stamp: verified_stamp,
                        dev: scan.dev,
                        ino: scan.ino,
                        inc: None,
                        hit: hit.clone(),
                    },
                );
            }
            return Ok(hit);
        }

        let found_mask: Vec<bool> = if scan.trailing_resets {
            scan.trailing_mask
        } else {
            scan.comm_mask
                .iter()
                .zip(scan.trailing_mask.iter())
                .map(|(&a, &b)| a || b)
                .collect()
        };
        let held_mask: Vec<bool> = if scan.trailing_resets {
            scan.trailing_held_mask
        } else {
            scan.comm_held_mask
                .iter()
                .zip(scan.trailing_held_mask.iter())
                .map(|(&a, &b)| a || b)
                .collect()
        };
        let found = found_mask.iter().filter(|&&b| b).count();
        let hit = TranscriptRulesHit {
            found,
            found_mask,
            held_mask,
            after_compaction: scan.view_after,
            compact_at: scan.view_compact_at,
            over_window: scan.view_cut && !scan.view_after && found == 0,
            mtime_s,
            call: scan.view_call,
        };
        let inc = if scan.can_inc {
            scan.head_mark.zip(scan.tail_mark).map(|(head_mark, tail_mark)| IncrementalRulesCursor {
                offset: scan.safe_end,
                head_mark,
                tail_mark,
                found_mask: scan.comm_mask,
                held_mask: scan.comm_held_mask,
                after_compaction: scan.comm_after,
                compact_at: scan.comm_compact_at,
                cut: scan.comm_cut,
                call: scan.comm_call,
            })
        } else {
            None
        };
        if verified_stamp.is_some() || inc.is_some() {
            store_transcript_rules_entry(
                key,
                TranscriptRulesEntry {
                    tick: 0,
                    stamp: verified_stamp,
                    dev: scan.dev,
                    ino: scan.ino,
                    inc,
                    hit: hit.clone(),
                },
            );
        }
        return Ok(hit);
    }

    // Packed fallback for non-standard rule IDs: decoded from byte 0 so asked once for the max window.
    let step = *TRANSCRIPT_RULES_STEPS.last().unwrap_or(&TRANSCRIPT_RULES_MAX_BYTES);
    let (chosen_bytes, cut) = transcript::tail(path, step).map_err(|e| e.to_string())?;
    let cb_hit = if is_jsonl { find_last_compact_boundary(&chosen_bytes) } else { None };
    let cb_off = cb_hit.map(|(off, _)| off);
    let cb_at = cb_hit.and_then(|(_, at)| at);
    let call = newest_own_call(&chosen_bytes);
    let slice = match cb_off {
        Some(off) => &chosen_bytes[off..],
        None => &chosen_bytes[..],
    };
    let mut view_mask = vec![false; expected.len()];
    let mut view_held = vec![false; expected.len()];
    scan_chunk_into_masks(slice, expected, &mut view_mask, &mut view_held);
    let found = view_mask.iter().filter(|&&b| b).count();
    let hit = TranscriptRulesHit {
        found,
        found_mask: view_mask,
        held_mask: view_held,
        after_compaction: cb_off.is_some(),
        compact_at: cb_at,
        over_window: cut && cb_off.is_none() && found == 0,
        mtime_s,
        call,
    };
    let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
    if verified_stamp.is_some() {
        store_transcript_rules_entry(
            key,
            TranscriptRulesEntry {
                tick: 0,
                stamp: verified_stamp,
                dev: meta.dev(),
                ino: meta.ino(),
                inc: None,
                hit: hit.clone(),
            },
        );
    }
    Ok(hit)
}

/// Moves when the reading rules above change: a kept answer of another reader is no answer.
const RULES_READER: u64 = 5;

/// What this front knows of files that stand as it read them, for the next one (http.rs KEPT_SEATS): the answers of settled transcripts, the turns of the last day, each agent's newest words and the store files without an always-on rule.
pub(crate) fn rules_kept() -> Value {
    let (Ok(talks), Ok(fires)) = (transcript_rules_cache().lock(), rules_cache().lock()) else { return Value::Null };
    let rows: Vec<_> = talks.entries.iter().filter(|(_, e)| e.stamp.is_some()).collect();
    let pi: Vec<(String, PiLedgerKept)> = pi_ledger_cache().lock().map(|c| c.iter().map(|(p, k)| (p.display().to_string(), k.clone())).collect()).unwrap_or_default();
    json!({"reader": RULES_READER, "rows": rows, "fires": fires.cache.iter().collect::<Vec<_>>(),
        "always": fires.always.iter().collect::<Vec<_>>(), "said": crate::sensors::said_kept(), "no_rule": fleetd_seats::guide::files_without_rule(), "pi": pi})
}

pub(crate) fn rules_held() -> bool { transcript_rules_cache().lock().is_ok_and(|c| !c.entries.is_empty()) }

/// Hold what the last front read. Each answer counts only while its file has the very stamp it was read at, or has grown from
/// it; a part that does not parse is as if absent.
pub(crate) fn hold_kept_rules(kept: &Value) {
    fn part<T: serde::de::DeserializeOwned>(kept: &Value, name: &str) -> Vec<T> { Vec::deserialize(&kept[name]).unwrap_or_default() }
    if kept["reader"] != RULES_READER { return; }
    for (key, entry) in part(kept, "rows") { store_transcript_rules_entry(key, entry); }
    if let Ok(mut fires) = rules_cache().lock() {
        for (path, entry) in part::<(PathBuf, CachedRulesFile)>(kept, "fires") {
            let bytes = entry.approx_bytes(&path);
            fires.cache.insert(path, entry, bytes);
        }
        fires.always.extend(part::<(u64, Vec<AlwaysRow>)>(kept, "always"));
    }
    crate::sensors::hold_said(part(kept, "said"));
    fleetd_seats::guide::hold_files_without_rule(part(kept, "no_rule"));
    if let Ok(mut pi) = pi_ledger_cache().lock() {
        for (path, kept) in part::<(String, PiLedgerKept)>(kept, "pi") { pi.insert(PathBuf::from(path), kept); }
    }
}

/// agy sends its rules file in the system prompt, which no transcript of it holds; its store keeps the newest request to the
/// model whole (`gen_metadata`), so the rules the model was given last are read there. Err: why that cannot be told.
pub(super) fn agy_newest_request(rec: &Map<String, Value>, session: &str, user_home: Option<&Path>, ids: &[String]) -> Result<TranscriptRulesHit, String> {
    if !transcript::session_id(session) { return Err("its record names no session".into()); }
    let home = crate::seat_culture::effective_home(rec, user_home).ok_or("its record names no home")?;
    let db = home.join(".gemini/antigravity-cli/conversations").join(format!("{session}.db"));
    let wal = db.with_extension("db-wal");
    let written = if wal.is_file() { &wal } else { &db };
    let (stamp, key) = (settled_file_stamp(written), (db.clone(), ids_hash(ids)));
    let mtime_s = fs::metadata(written).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    let still = |hit: &TranscriptRulesHit| hit.found > 0 && hit.mtime_s.zip(mtime_s).is_some_and(|(read, now)|
        now - read < fleetd_infra::filecache::IDLE.as_secs_f64() && seat_started_at(rec).is_none_or(|start| read >= start));
    if let Some(hit) = transcript_rules_cache().lock().ok()
        .and_then(|c| c.entries.get(&key).filter(|e| stamp.is_some() && e.stamp == stamp || still(&e.hit)).map(|e| e.hit.clone())) { return Ok(hit); }
    let data = fleetd_seats::agy_signin::newest_request(&db)?;
    let mut found_mask = vec![false; ids.len()];
    let mut held_mask = vec![false; ids.len()];
    scan_chunk_into_masks(&data, ids, &mut found_mask, &mut held_mask);
    let found = found_mask.iter().filter(|&&b| b).count();
    let hit = TranscriptRulesHit { found, found_mask, held_mask, after_compaction: false, compact_at: None, over_window: false, mtime_s, call: None };
    let (dev, ino) = stamp.map_or((0, 0), |s| (s.dev, s.ino));
    store_transcript_rules_entry(key, TranscriptRulesEntry { tick: 0, stamp, dev, ino, inc: None, hit: hit.clone() });
    Ok(hit)
}

/// The rules dot of an agy agent: what its newest request holds, and what stands in its transcript. Rules that
/// neither shows are not known to be missing.
pub(super) fn check_rules_from_agy(
    rec: &Map<String, Value>,
    talk: Option<&Result<TranscriptRulesHit, String>>,
    asked: Result<TranscriptRulesHit, String>,
    expected: &[ExpectedRule],
    now: f64,
) -> Value {
    let said = talk.and_then(|t| t.as_ref().ok());
    let holds = |hit: Option<&TranscriptRulesHit>, i: usize| hit.is_some_and(|h| h.found_mask.get(i).copied().unwrap_or(false));
    let mask: Vec<bool> = (0..expected.len()).map(|i| holds(said, i) || holds(asked.as_ref().ok(), i)).collect();
    let held: Vec<bool> = (0..expected.len())
        .map(|i| said.is_some_and(|h| h.held_mask.get(i).copied().unwrap_or(false)) || asked.as_ref().ok().is_some_and(|h| h.held_mask.get(i).copied().unwrap_or(false)))
        .collect();
    let (found, total, newer, held_back) = summarize_rules(expected, &mask, &held, seat_started_at(rec));
    let age = asked.as_ref().ok().or(said).and_then(|h| h.mtime_s).map(|t| age_since(now, t));
    let why = match &asked {
        Ok(hit) if hit.found > 0 => return dot_obj(rules_verdict(found, total), format_rules_reading(found, total, "in its newest request", newer, held_back), age),
        _ if found >= total => return dot_obj("trusted", format_rules_reading(found, total, "in transcript", newer, held_back), age),
        Ok(_) => "its newest request shows none",
        Err(why) => why.as_str(),
    };
    dot_obj("unknown", format!("cannot tell: agy sends its rules file in the system prompt, and {why}; {found} of {total} rules in transcript"), age)
}

/// The last bytes of a pi ledger a start row is read from. The seat rows stand at each start and the ledger grows with
/// every call, so the newest one is read from the end and never from the whole file (a page is on a diet).
const PI_LEDGER_TAIL_BYTES: u64 = 4 << 20;

const PI_LEDGER_FIRST_BYTES: u64 = 256 << 10;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PiLedgerKept {
    off: u64,
    /// What this front read of it: the last 256 KB at first, then only what the ledger grew by.
    read: u64,
    row: Option<Value>,
}

static PI_LEDGER_CACHE: OnceLock<Mutex<HashMap<PathBuf, PiLedgerKept>>> = OnceLock::new();

fn pi_ledger_cache() -> &'static Mutex<HashMap<PathBuf, PiLedgerKept>> {
    PI_LEDGER_CACHE.get_or_init(Default::default)
}

/// The bytes of a file from `start` up to `end`, read plainly: not through the filecache, so nothing whole is kept.
fn read_span(path: &Path, start: u64, end: u64) -> Option<Vec<u8>> {
    // fail-open-allow: a ledger that cannot be read holds no start row, which reads as absent, never as a verdict.
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The newest `ev: "seat"` row of what was read, or None where it holds none.
fn newest_start_row(bytes: &[u8]) -> Option<Value> {
    bytes
        .rsplit(|&b| b == b'\n')
        .filter(|l| l.first() == Some(&b'{'))
        .find_map(|l| serde_json::from_slice::<Value>(l).ok()
            .filter(|r| r.get("ev").and_then(Value::as_str) == Some("seat")))
}

fn pi_ledger_state(path: &Path) -> Option<PiLedgerKept> {
    let len = fs::metadata(path).ok()?.len();
    let mut cache = pi_ledger_cache().lock().unwrap_or_else(|p| p.into_inner());
    let (mut off, mut read, mut row) = cache.get(path).map(|k| (k.off, k.read, k.row.clone())).unwrap_or((0, 0, None));
    if len < off { off = 0; read = 0; row = None; }
    let had_off = off != 0;
    // What was read to: the end of the last whole line of this read. A line still being written is read again whole.
    let line_end = |bytes: &[u8], start: u64| bytes.iter().rposition(|&b| b == b'\n').map_or(start, |i| start + i as u64 + 1);
    let start = if had_off { off } else { len - PI_LEDGER_FIRST_BYTES.min(len) };
    let mut bytes = read_span(path, start, len)?;
    read += len - start;
    off = line_end(&bytes, start);
    let found = newest_start_row(&bytes);
    if found.is_some() {
        row = found;
    } else if row.is_none() && !had_off && len > PI_LEDGER_FIRST_BYTES {
        // A seat that has worked long since its start writes its start row far from the end: one window back at a
        // time until it is found. The result is kept, so this is read once.
        let mut end = len;
        while row.is_none() && end > 0 {
            let start = end.saturating_sub(PI_LEDGER_TAIL_BYTES);
            bytes = read_span(path, start, end)?;
            read += end - start;
            if end == len { off = line_end(&bytes, start); }
            row = newest_start_row(&bytes);
            // The window's first line may be cut: the next one ends after it, and reads it whole.
            let cut = bytes.iter().position(|&b| b == b'\n').map(|i| start + i as u64 + 1).filter(|&n| n < end);
            end = if start == 0 { 0 } else { cut.unwrap_or(start) };
        }
    }
    let kept = PiLedgerKept { off, read, row };
    cache.insert(path.to_path_buf(), kept.clone());
    Some(kept)
}

/// The rules a pi seat loaded at its newest start, from its own ledger: the file the launch line's DIR holds
/// (`pi-local-ledger.jsonl`), whose `ev: "seat"` row names each rules file with its characters. A pi seat reads no
/// Claude transcript, so this is where its rules are told. None: the ledger holds no start row to read.
fn pi_ledger_rules(run_dir: &str, _expected_ids: &[String], now: f64) -> Option<Value> {
    let row = pi_ledger_state(&Path::new(run_dir).join("pi-local-ledger.jsonl"))?.row?;
    let names: Vec<&str> = row.get("rules").and_then(Value::as_array)?.iter().filter_map(|r| r.as_str()).collect();
    if names.is_empty() { return None; }
    let age = row.get("t").and_then(Value::as_f64).filter(|&t| t > 0.0).map(|t| age_since(now, t));
    let chars = row.get("rules_chars").and_then(Value::as_u64);
    // The ledger names files but holds no rule content, so we cannot count found against expected without reading
    // each file. Name them without a verdict: "unknown", not "trusted" for any non-empty list.
    let reading = format!("{} rules files it loaded at its start, {}: {}", names.len(),
        chars.map_or_else(|| "no count of their characters".to_owned(), |c| format!("{c} chars")), names.join(", "));
    Some(dot_obj("unknown", reading, age))
}

pub(super) fn check_rules_from_transcript(
    rec: &Map<String, Value>,
    session: &str,
    talk: Option<&Result<TranscriptRulesHit, String>>,
    expected: &[ExpectedRule],
    expected_ids: &[String],
    now: f64,
) -> Value {
    if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") && crate::seat_culture::vendor_cli_word(rec) == Some("devin") {
        return with_guide_file(rec, check_rules_from_devin_talk(rec, session, expected, expected_ids, now), expected_ids);
    }
    if let Some(dir) = fleetd_seats::recipe::pi_run_dir(rec) {
        return pi_ledger_rules(&dir, expected_ids, now).unwrap_or_else(|| dot_obj("unknown", "not known for this kind of agent", None));
    }
    let Some(talk) = talk else {
        return dot_obj("unknown", "no readable transcript for this seat", None);
    };
    match talk {
        Ok(hit) => {
            let age = hit.mtime_s.map(|t| age_since(now, t));
            if hit.over_window {
                return dot_obj(
                    "unknown",
                    format!("compaction boundary past {} MiB transcript window", TRANSCRIPT_RULES_MAX_BYTES >> 20),
                    age,
                );
            }
            // A compaction whose time does not read may be newer than any rule: every rule is owed.
            let seat_since = [seat_started_at(rec), hit.compact_at].into_iter().flatten().reduce(f64::max);
            let seat_since = seat_since.filter(|_| !hit.after_compaction || hit.compact_at.is_some());
            let (found, total, newer, held_back) = summarize_rules(expected, &hit.found_mask, &hit.held_mask, seat_since);
            let place = if hit.after_compaction { "in transcript since compaction" } else { "in transcript" };
            let reading = format_rules_reading(found, total, place, newer, held_back);
            dot_obj(rules_verdict(found, total), reading, age)
        }
        Err(why) => dot_obj("unknown", format!("transcript unreadable: {why}"), None),
    }
}

pub(super) fn with_guide_file(rec: &Map<String, Value>, mut cell: Value, expected_ids: &[String]) -> Value {
    use fleetd_seats::guide::{limited_rules_file, CUT_GUIDE_WORDS, NEXT_START_WORDS};
    let Some((path, max)) = limited_rules_file(rec) else { return cell };
    let Ok(got) = fleetd_infra::fs::configwrite::read_cached(&path) else { return cell };
    let text: &str = &got.content;
    let verdict = cell["verdict"].as_str().unwrap_or("").to_owned();
    let note = if text.len() > max {
        let read = &text[..(0..=max).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0)];
        let rules = expected_ids.iter().any(|id| has_injected_rule_id(text, id) && !has_injected_rule_id(read, id));
        if verdict == "trusted" {
            cell["verdict"] = json!("partial");
        }
        let cut = if rules { "the last rules are cut" } else { "its end is cut" };
        format!("its guide is {} {CUT_GUIDE_WORDS} Devin reads ({},{:03}): {cut}", text.len() - max, max / 1000, max % 1000)
    } else {
        let written = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
        let later = written.zip(seat_started_at(rec)).is_some_and(|(file, seat)| file > seat);
        if !later || !matches!(verdict.as_str(), "partial" | "disagree") {
            return cell;
        }
        format!("its guide was written again after it started: it reads that {NEXT_START_WORDS}")
    };
    let said = cell["reading"].as_str().unwrap_or("").to_owned();
    cell["reading"] = json!(format!("{said}; {note}"));
    cell
}

fn rules_verdict(found: usize, total: usize) -> &'static str {
    if found == 0 {
        "disagree"
    } else if found >= total {
        "trusted"
    } else {
        "partial"
    }
}

#[derive(Clone)]
struct DevinRulesEntry {
    tick: u64,
    known: fleetd_seats::devinstore::LiveTalkKnown,
    found_mask: Vec<bool>,
    held_mask: Vec<bool>,
    newest_at: i64,
    nodes_walked: usize,
    bytes_walked: usize,
    cut: bool,
}

impl Ticked for DevinRulesEntry { fn tick_mut(&mut self) -> &mut u64 { &mut self.tick } }
type DevinRulesCache = TickLru<(PathBuf, String, u64), DevinRulesEntry, DEVIN_RULES_CACHE_MAX>;
static DEVIN_RULES_CACHE: OnceLock<Mutex<DevinRulesCache>> = OnceLock::new();

fn devin_rules_cache() -> &'static Mutex<DevinRulesCache> {
    DEVIN_RULES_CACHE.get_or_init(Default::default)
}

fn store_devin_rules_entry(key: (PathBuf, String, u64), entry: DevinRulesEntry) {
    if let Ok(mut c) = devin_rules_cache().lock() {
        c.insert(key, entry);
    }
}

fn evict_devin_rules_entry(key: &(PathBuf, String, u64)) {
    if let Ok(mut c) = devin_rules_cache().lock() {
        c.entries.remove(key);
    }
}

/// A running Devin has no transcript file (it is written at exit): its rules are counted in the live store.
pub(super) fn check_rules_from_devin_talk(
    rec: &Map<String, Value>,
    session: &str,
    expected: &[ExpectedRule],
    expected_ids: &[String],
    now: f64,
) -> Value {
    let raw_total = expected_ids.len();
    if !transcript::session_id(session) {
        return dot_obj("unknown", "seat record names no session", None);
    }
    let Some(store_path) = fleetd_seats::devinstore::store_of(rec) else {
        return dot_obj("unknown", "live talk unreadable: its record names no Devin data home", None);
    };
    let key = (store_path, session.to_owned(), ids_hash(expected_ids));
    let prev = devin_rules_cache()
        .lock()
        .ok()
        .and_then(|c| c.entries.get(&key).cloned())
        .filter(|e| e.found_mask.len() == raw_total);
    let prev_known = prev.as_ref().map(|e| e.known);
    let max_bytes = TRANSCRIPT_RULES_MAX_BYTES as usize;

    let mut mask = vec![false; raw_total];
    let mut held = vec![false; raw_total];
    let step = match fleetd_seats::devinstore::live_talk_since(rec, session, DEVIN_TALK_MAX_NODES, max_bytes, prev_known, |said| {
        scan_chunk_into_masks(said.as_bytes(), expected_ids, &mut mask, &mut held);
        !mask.iter().all(|&b| b)
    }) {
        Ok(step) => step,
        Err(why) => {
            evict_devin_rules_entry(&key);
            return dot_obj("unknown", format!("live talk unreadable: {why}"), None);
        }
    };

    let (final_mask, final_held, newest_at, cut) = if step.unchanged {
        let cached = prev.as_ref().expect("unchanged implies cached entry");
        if let Ok(mut c) = devin_rules_cache().lock() {
            c.hit(&key, |_| true);
        }
        (cached.found_mask.clone(), cached.held_mask.clone(), cached.newest_at, cached.cut)
    } else if step.reached_known {
        let cached = prev.as_ref().expect("reached_known implies cached entry");
        let all_in_delta = mask.iter().all(|&b| b);
        let merged_nodes = cached.nodes_walked.saturating_add(step.nodes_walked);
        let merged_bytes = cached.bytes_walked.saturating_add(step.bytes_walked);
        if all_in_delta {
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: step.ino,
                head: step.head,
                head_at: step.head_at,
                head_hash: step.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: mask.clone(),
                    held_mask: held.clone(),
                    newest_at: step.newest_at,
                    nodes_walked: step.nodes_walked,
                    bytes_walked: step.bytes_walked,
                    cut: false,
                },
            );
            (mask, held, step.newest_at, false)
        } else if !cached.cut && merged_nodes <= DEVIN_TALK_MAX_NODES && merged_bytes <= max_bytes {
            for (dst, &src) in mask.iter_mut().zip(cached.found_mask.iter()) {
                *dst |= src;
            }
            for (dst, &src) in held.iter_mut().zip(cached.held_mask.iter()) {
                *dst |= src;
            }
            let newest = step.newest_at.max(cached.newest_at);
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: step.ino,
                head: step.head,
                head_at: step.head_at,
                head_hash: step.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: mask.clone(),
                    held_mask: held.clone(),
                    newest_at: newest,
                    nodes_walked: merged_nodes,
                    bytes_walked: merged_bytes,
                    cut: false,
                },
            );
            (mask, held, newest, false)
        } else {
            // Window bound crossed or prior snapshot was cut: take an exact fresh walk so semantics match uncached live_talk.
            let mut full_mask = vec![false; raw_total];
            let mut full_held = vec![false; raw_total];
            let full = match fleetd_seats::devinstore::live_talk_since(rec, session, DEVIN_TALK_MAX_NODES, max_bytes, None, |said| {
                scan_chunk_into_masks(said.as_bytes(), expected_ids, &mut full_mask, &mut full_held);
                !full_mask.iter().all(|&b| b)
            }) {
                Ok(full) => full,
                Err(why) => {
                    evict_devin_rules_entry(&key);
                    return dot_obj("unknown", format!("live talk unreadable: {why}"), None);
                }
            };
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: full.ino,
                head: full.head,
                head_at: full.head_at,
                head_hash: full.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: full_mask.clone(),
                    held_mask: full_held.clone(),
                    newest_at: full.newest_at,
                    nodes_walked: full.nodes_walked,
                    bytes_walked: full.bytes_walked,
                    cut: full.cut,
                },
            );
            (full_mask, full_held, full.newest_at, full.cut)
        }
    } else {
        let known = fleetd_seats::devinstore::LiveTalkKnown {
            ino: step.ino,
            head: step.head,
            head_at: step.head_at,
            head_hash: step.head_hash,
        };
        store_devin_rules_entry(
            key,
            DevinRulesEntry {
                tick: 0,
                known,
                found_mask: mask.clone(),
                held_mask: held.clone(),
                newest_at: step.newest_at,
                nodes_walked: step.nodes_walked,
                bytes_walked: step.bytes_walked,
                cut: step.cut,
            },
        );
        (mask, held, step.newest_at, step.cut)
    };

    let (found, total, newer, held_back) = summarize_rules(expected, &final_mask, &final_held, seat_started_at(rec));
    let age = Some(age_since(now, newest_at as f64));
    if cut && (found < total || found == 0) {
        return dot_obj("unknown", format!("{found} of {total} rules in the newest part of a live talk too long to read whole"), age);
    }
    let reading = format_rules_reading(found, total, "in live talk", newer, held_back);
    dot_obj(rules_verdict(found, total), reading, age)
}
