//! THE CLASS IT CURES. Text in the user channel binds where hook text does not, so the card rides the compaction
//! carry beside the owner words.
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
//! counts it, "too long for the card". No grant for the seat, no card: "". A list or a record that does not read is said
//! ([`NOT_READ`]): it is never the silence of a seat with no grant.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::scoped_words::{pick, Who};
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::Value;

/// The pinned list of owner-words record ids that are standing grants.
pub const RECORDS_SETTING: &str = "compaction.standing_grant_records";
/// The card's own bound, in characters.
pub const MAX_CHARS_SETTING: &str = "compaction.grants_card_max_chars";
pub const DEFAULT_MAX_CHARS: i64 = 3500;
pub const TITLE: &str = "STANDING GRANTS (the owner's standing authorizations, verbatim from his owner-words record: a yes to one of a kind is the yes to the next of that kind — do it, tell him in one line; only money, logins, a public post or release beyond his standing words, and deleting what cannot come back are still asked).";
/// What no grant covers, in the words of store premise `public-push-release-money-and-logins-are-the-owners-call`.
pub const STILL_HIS: &str = "Still only the owner's call: money, logins, public pushes or releases beyond his standing words (store premise public-push-release-money-and-logins-are-the-owners-call), and deleting what cannot come back.";
/// The command that prints every grant for a seat, past any bound.
pub const PRINT_ALL: &str = "fleet settings get compaction.standing_grant_records";

/// The one line said where the grants do not read: never "" then, which a seat reads as nothing granted.
pub const NOT_READ: &str = "HIS GRANTS COULD NOT BE READ just now, so none is shown; that does not mean he granted nothing.";

/// Whose standing rules are which: `<seat, @seat, family, tier or *>=<record id>[#<sentence>][,...]` words.
pub const RULES_SETTING: &str = "compaction.standing_rule_records";
/// The bound of the rules group, in characters.
pub const RULES_MAX_CHARS_SETTING: &str = "compaction.standing_rules_max_chars";
pub const DEFAULT_RULES_MAX_CHARS: i64 = 3000;
pub const RULES_TITLE: &str = "HIS STANDING RULES, all of them in force; they are rules to keep and grant no permission:";

const UNREADABLE: &str = "provenance not readable";
const NOT_HIS: &str = "record id not in his record";
const NOT_PROVEN: &str = "not proven to be typed by him";
const PASTED: &str = "holds pasted text";
const WITHDRAWN: &str = "withdrawn from his record";
const CHANGED: &str = "record changed since first read";
const NO_RECIPIENT: &str = "recipient not derivable";

/// The card for `seat`, rendered now from the settings and the record as they stand: "" when there are none.
pub fn card(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> String {
    let records: Vec<String> = match settings.get(RECORDS_SETTING) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        None => Vec::new(),
        Some(_) => return not_read("the setting"),
    };
    let Some(seat) = seat.filter(|s| !s.trim().is_empty()) else { return String::new() };
    if records.is_empty() {
        return String::new();
    }
    let path = record_file(global_dir, settings);
    let index = snapshot(&path);
    let gone = withdrawals(&path);
    let owners = owner_names(settings);
    let mut acts_cache: Option<Arc<Acts>> = None;
    let mut rows = Vec::new();
    let mut unshown: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut seen = HashSet::new();
    for ident in records.iter().map(|r| r.trim()).filter(|r| !r.is_empty()) {
        if !seen.insert(ident.to_string()) {
            continue;
        }
        match judge(ident, &owners, &index, &gone, &mut acts_cache, &path) {
            Ok(grant) if grant.seat == seat => rows.push(grant),
            Ok(_) => {}
            Err(why) => *unshown.entry(why).or_insert(0) += 1,
        }
    }
    render(&rows, &unshown, max_chars(settings))
}

fn not_read(what: &str) -> String {
    format!("{NOT_READ} Not readable: {what}. Look before you ask him again: {PRINT_ALL}")
}

/// `text` without the card and the rules group that head it ([`card`], [`rules`]), each closed by a blank line.
pub fn without_head(text: &str) -> &str {
    let after = |text: &'_ str, opens: &str, shuts: &str| {
        text.starts_with(opens).then(|| text.find(shuts).map(|at| at + shuts.len())).flatten().unwrap_or(0)
    };
    let text = &text[after(text, TITLE, &format!("\n{STILL_HIS}\n\n"))..];
    let text = &text[after(text, NOT_READ, "\n\n")..];
    &text[after(text, RULES_TITLE, "\n\n")..]
}

/// The HIS STANDING RULES group for `who`, from the words of [`RULES_SETTING`] that are theirs ([`pick`]): "" when none names
/// them, and then nothing is read. One line a rule, in the setting's order: the Pacific date, his words (line breaks
/// joined), the record id. `<id>#<n>` gives the record's n-th sentence alone. Past the bound the longest whole rule gives
/// way to its first sentence, then rules are left out from the end; a sentence is never cut. A rule left out is named in
/// the log, and never shown: an id that is not in the record, was withdrawn or changed, or is not his own typing.
pub fn rules(global_dir: &Path, settings: &BTreeMap<String, Value>, who: Who<'_>) -> String {
    let words = settings.get(RULES_SETTING).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let Some(list) = pick(words, who, Some) else { return String::new() };
    let max = match settings.get(RULES_MAX_CHARS_SETTING).and_then(Value::as_i64) {
        Some(n) => n.max(1) as usize,
        None => DEFAULT_RULES_MAX_CHARS as usize,
    };
    let owners = owner_names(settings);
    let path = record_file(global_dir, settings);
    let (index, gone) = (snapshot(&path), withdrawals(&path));
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for token in list.split(',').map(str::trim).filter(|t| !t.is_empty() && seen.insert(*t)) {
        match rule(token, &owners, &index, &gone, &path) {
            Ok(rule) => rows.push(rule),
            Err(why) => left_out(token, why),
        }
    }
    fit_rules(rows, max)
}

fn owner_names(settings: &BTreeMap<String, Value>) -> Vec<String> {
    settings.get("chat.owner_names").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(|n| n.trim().to_lowercase()).collect()
}

/// The words of `row` as his own typing, for a rule and a grant alike. Attribution keeps paste envelopes: a record with one is
/// left out whole, rather than quote someone else, cut his words or move a `#n` pin.
fn own_words<'a>(row: &'a serde_json::Map<String, Value>, owners: &[String]) -> Result<std::borrow::Cow<'a, str>, &'static str> {
    // speaker_fields omits the field without a speaker table. An array names several segments, not an untagged prompt.
    let speaker = match row.get("speaker") {
        None => String::new(),
        Some(Value::String(name)) => name.to_lowercase(),
        Some(_) => return Err(NOT_PROVEN),
    };
    let his = matches!(speaker.as_str(), "" | "owner" | "default") || owners.contains(&speaker);
    if !his || fleetd_infra::ownerwords::private(row) {
        return Err(NOT_PROVEN);
    }
    let words = fleetd_infra::ownerwords::attributed(row).map_err(|_| NOT_PROVEN)?;
    if fleetd_infra::ownerwords::strip_pasted(&words) == words.as_ref() { Ok(words) } else { Err(PASTED) }
}

struct Rule {
    token: String,
    record: String,
    date: String,
    words: String,
    /// The words are one sentence of the record, not all of it.
    part: bool,
}

impl Rule {
    fn line(&self) -> String {
        let part = if self.part { "one sentence of " } else { "" };
        format!("- {}: {} ({part}record {})", self.date, self.words, self.record)
    }
}

fn rule(token: &str, owners: &[String], index: &Record, gone: &Gone, path: &Path) -> Result<Rule, &'static str> {
    let (ident, nth) = match token.split_once('#') {
        Some((ident, n)) => (ident, Some(n.parse::<usize>().ok().filter(|n| *n > 0).ok_or("no such sentence")?)),
        None => (token, None),
    };
    let row = &standing(ident, index, gone, path)?;
    let words = own_words(row.as_object().ok_or(NOT_PROVEN)?, owners)?;
    let words = match nth {
        Some(n) => sentences(&words).get(n - 1).ok_or("no such sentence")?.to_string(),
        None => words.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" "),
    };
    if words.is_empty() {
        return Err(NOT_PROVEN);
    }
    let at = pacific(row.get("at").and_then(Value::as_str).unwrap_or(""));
    Ok(Rule { token: token.into(), record: ident.into(), date: at.chars().take(10).collect(), words, part: nth.is_some() })
}

/// The sentences of `text`: each ends at a line break, or at `.`, `!` or `?` before a space.
fn sentences(text: &str) -> Vec<&str> {
    let (mut out, mut from) = (Vec::new(), 0);
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let ends = c == '\n' || (matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|(_, next)| next.is_whitespace()));
        if ends {
            out.push(&text[from..at + c.len_utf8()]);
            from = at + c.len_utf8();
        }
    }
    out.push(&text[from..]);
    out.into_iter().map(str::trim).filter(|s| !s.is_empty()).collect()
}

fn fit_rules(mut rows: Vec<Rule>, max: usize) -> String {
    let text = |rows: &[Rule]| std::iter::once(RULES_TITLE.to_string()).chain(rows.iter().map(Rule::line)).collect::<Vec<_>>().join("\n");
    while text(&rows).chars().count() > max {
        let longest = rows.iter_mut().filter(|r| !r.part && sentences(&r.words).len() > 1).max_by_key(|r| r.words.chars().count());
        match longest {
            Some(rule) => {
                rule.words = sentences(&rule.words)[0].to_string();
                rule.part = true;
            }
            None => match rows.pop() {
                Some(rule) => left_out(&rule.token, "too long for the group"),
                None => break,
            },
        }
    }
    if rows.is_empty() { String::new() } else { text(&rows) }
}

static SAID: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Name a rule that is not shown, once a process for each reason: every publish renders the group again.
fn left_out(token: &str, why: &str) {
    let line = format!("{RULES_SETTING}: {token} is not shown: {why}");
    if SAID.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(line.clone()) {
        eprintln!("{line}");
    }
}

fn record_file(global_dir: &Path, settings: &BTreeMap<String, Value>) -> PathBuf {
    const KEY: &str = "quote_check.record_file";
    let catalog = crate::settings::catalog::Catalog::shipped_fleet_arc();
    let raw = [
        settings.get(KEY).and_then(Value::as_str),
        catalog.default_of(KEY).and_then(|v| v.as_str()),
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

#[derive(Clone)]
struct Record {
    rows: HashMap<Arc<str>, (u64, u32)>,
    /// The file the places are of, kept open so a record put in its place cannot answer for them.
    file: Option<Arc<File>>,
    why: Option<&'static str>,
}

impl Record {
    /// The row `id` names, None when the record holds none; a line that no longer reads as that row proves nothing.
    fn row(&self, id: &str) -> Option<Result<Value, &'static str>> {
        let &(at, len) = self.rows.get(id)?;
        let line = self.file.as_ref().and_then(|f| pread_exact_range(f, at, len as usize).ok());
        let row = line.and_then(|l| serde_json::from_slice::<Value>(&l).ok());
        Some(row.filter(|r| r.get("id").and_then(Value::as_str) == Some(id)).ok_or(UNREADABLE))
    }
}

const CACHE_CAP: usize = 16;
const PROBE_BYTES: usize = 64;
const SETTLE_S: f64 = 2.0;

/// The one workspace stamp ([`FileStamp`]): dev, ino, len, mtime and ctime all carried.
fn stamp_of(meta: &fs::Metadata) -> FileStamp {
    FileStamp::from_meta(meta)
}

fn is_settled(meta: &fs::Metadata) -> bool {
    #[cfg(test)]
    let now = fleetd_infra::time::unix_now_ns().map(|ns| ns as f64 / 1e9).unwrap_or(0.0);
    #[cfg(not(test))]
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
    stamp: FileStamp,
    end: u64,
    probe: Vec<u8>,
    rec: Arc<Record>,
}

static HELD: OnceLock<Mutex<Vec<HeldRecord>>> = OnceLock::new();

fn held() -> &'static Mutex<Vec<HeldRecord>> {
    HELD.get_or_init(Default::default)
}

type LruCache<T> = Mutex<Vec<(PathBuf, FileStamp, T)>>;
type SidecarCache<T> = LruCache<Arc<T>>;

fn lru_get<T: Clone>(cache: &LruCache<T>, path: &Path, stamp: FileStamp) -> Option<T> {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let pos = map.iter().position(|(p, s, _)| p == path && *s == stamp)?;
    let val = map[pos].2.clone();
    if pos + 1 < map.len() {
        let hit = map.remove(pos);
        map.push(hit);
    }
    Some(val)
}

fn lru_put<T>(cache: &LruCache<T>, path: &Path, stamp: FileStamp, val: T) {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(p, _, _)| p != path);
    while map.len() >= CACHE_CAP {
        map.remove(0);
    }
    map.push((path.to_path_buf(), stamp, val));
}

fn extend_held_record(
    path: &Path,
    stamp: FileStamp,
    prev_end: u64,
    prev_probe: Vec<u8>,
    prev_rec: Arc<Record>,
) -> Result<Option<Arc<Record>>, ()> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|_| ())?;
    let fmeta = file.metadata().map_err(|_| ())?;
    if !fmeta.is_file()
        || (fmeta.dev(), fmeta.ino()) != (stamp.dev, stamp.ino)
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
    let tail_end = parse_lines(&tail, prev_end, &mut next);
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
            (h.stamp.dev == stamp.dev && h.stamp.ino == stamp.ino && stamp.len >= h.end && h.rec.why.is_none())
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
    let opened = open_no_follow(path, OpenOptions::new().read(true), true).and_then(|file| {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let bytes = pread_exact_range(&file, 0, meta.len() as usize)?;
        Ok((file, bytes))
    });
    let (rec, end, probe) = match opened {
        Ok((file, bytes)) => {
            let mut parsed = Record { rows: HashMap::new(), file: Some(Arc::new(file)), why: None };
            let end = parse_lines(&bytes, 0, &mut parsed);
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

fn store_held(path: &Path, stamp: FileStamp, end: u64, probe: Vec<u8>, rec: Arc<Record>) {
    let mut map = held().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|h| h.path != path);
    while map.len() >= CACHE_CAP {
        map.remove(0);
    }
    map.push(HeldRecord { path: path.to_path_buf(), stamp, end, probe, rec });
}

fn unreadable(why: &'static str) -> Record {
    Record { rows: HashMap::new(), file: None, why: Some(why) }
}

/// `Index._read`/`_add`: every first row by id; a line that does not parse, or holds no id or text, makes the whole
/// record corrupt (which is no card for any grant); a torn tail is an incomplete record, also no card. `bytes` stand at
/// `base` in the file.
fn parse_lines(bytes: &[u8], base: u64, rec: &mut Record) -> usize {
    let end = bytes.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
    let incomplete = end < bytes.len();
    let mut corrupt = false;
    let mut next = base;
    for line in bytes[..end].split(|b| *b == b'\n') {
        let at = next;
        next += line.len() as u64 + 1;
        if line.is_empty() {
            continue;
        }
        let row = serde_json::from_slice::<Value>(line).ok().filter(Value::is_object);
        let (Some(id), Some(_), Ok(len)) = (
            row.as_ref().and_then(|r| r.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty()),
            row.as_ref().and_then(|r| r.get("text")).and_then(Value::as_str),
            u32::try_from(line.len()),
        ) else {
            corrupt = true;
            continue;
        };
        if !rec.rows.contains_key(id) {
            rec.rows.insert(id.into(), (at, len));
        }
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

struct Gone {
    ids: HashSet<String>,
    why: Option<&'static str>,
}

static WITHDRAWALS: OnceLock<SidecarCache<Gone>> = OnceLock::new();

fn withdrawals(record: &Path) -> Arc<Gone> {
    let cache = WITHDRAWALS.get_or_init(Default::default);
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
    Read(Vec<u8>, FileStamp, bool),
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

struct Acts {
    bound: HashMap<String, HashSet<String>>,
    corrupt: bool,
    complete: bool,
}

static ACTS: OnceLock<SidecarCache<Acts>> = OnceLock::new();

fn acts(record: &Path) -> Arc<Acts> {
    let cache = ACTS.get_or_init(Default::default);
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

static FIRSTS: OnceLock<Mutex<Firsts>> = OnceLock::new();

fn firsts() -> &'static Mutex<Firsts> {
    FIRSTS.get_or_init(Default::default)
}

/// The whole record row `ident` names now, or why it proves nothing: the reader a grant is judged by, for a caller that points at
/// his words and grants nothing (fleetd-chat askedbefore). Who typed the row is the caller's to ask.
pub fn standing_row(global_dir: &Path, settings: &BTreeMap<String, Value>, ident: &str) -> Result<Value, &'static str> {
    let path = record_file(global_dir, settings);
    standing(ident, &snapshot(&path), &withdrawals(&path), &path)
}

/// Verify that `ident` names a standing, non-withdrawn owner-words record holding the owner's own typed words
/// (the same proof [`judge`] requires, without binding it to one seat). Returns the verified words on `Ok`, or why
/// the record proves nothing.
pub fn verified_owner_word(global_dir: &Path, settings: &BTreeMap<String, Value>, ident: &str) -> Result<String, &'static str> {
    let ident = ident.trim();
    if ident.is_empty() {
        return Err(NOT_HIS);
    }
    let row = standing_row(global_dir, settings, ident)?;
    let owners = owner_names(settings);
    let words = own_words(row.as_object().ok_or(NOT_PROVEN)?, &owners)?;
    if words.trim().is_empty() {
        return Err(NOT_PROVEN);
    }
    Ok(words.into_owned())
}

/// The row `ident` names, as it stands now and stood at this process's first read.
fn standing(ident: &str, index: &Record, gone: &Gone, path: &Path) -> Result<Value, &'static str> {
    if index.why.is_some() || gone.why.is_some() {
        return Err(UNREADABLE);
    }
    if !index.rows.contains_key(ident) {
        return Err(NOT_HIS);
    }
    if gone.ids.contains(ident) {
        return Err(WITHDRAWN);
    }
    let row = index.row(ident).ok_or(NOT_HIS)??;
    let text = row.get("text").and_then(Value::as_str).ok_or(UNREADABLE)?;
    let first = firsts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry((path.to_path_buf(), ident.to_string()))
        .or_insert_with(|| text.to_owned())
        .clone();
    if text != first {
        return Err(CHANGED);
    }
    Ok(row)
}

/// `standinggrants.judge`: the grant that `ident` names now, or why it is not one.
fn judge(ident: &str, owners: &[String], index: &Record, gone: &Gone, acts_cache: &mut Option<Arc<Acts>>, path: &Path) -> Result<Grant, &'static str> {
    let row = &standing(ident, index, gone, path)?;
    let words = own_words(row.as_object().ok_or(NOT_PROVEN)?, owners)?;
    match recipient(row, acts_cache, path)? {
        Some(seat) => Ok(Grant {
            record: ident.to_string(),
            words: words.into_owned(),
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

/// `standinggrants.render`: "" with no rows, or [`NOT_READ`] when the record did not say whose they are. A grant whose whole row does not fit inside `max_chars` is not shown and is
/// counted "too long for the card"; the title and the owner's-call line always stand.
fn render(rows: &[Grant], unshown: &BTreeMap<&'static str, usize>, max_chars: i64) -> String {
    if rows.is_empty() {
        return if unshown.contains_key(UNREADABLE) { not_read("the record of his words") } else { String::new() };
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
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."); // not-tree-reader: the blackbox grants-card fixture
        // blackbox/ and export/manifest.json are both held out of the source export, so a missing
        // manifest marks the clean copy: there the recorded fixture skips by name, while the
        // development tree still fails on its absence.
        let fixture = root.join("blackbox/06-hooks-rulehost/prior-hotfix-cf5730477f62-standing-grants-card.json");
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
        let (seat, render) = sc["steps"][0]["renders"].as_object().unwrap().iter().next().unwrap();
        let want = render["card"].as_str().unwrap();
        let got = card(&dir, &settings, Some(seat.as_str()));
        assert_eq!(got, want, "\nGOT {got:?}\nWANT {want:?}");
        assert!(got.contains("next of that kind") && !got.contains("covers nothing wider"), "{got}");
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
        // Past the settle window on the shifted clock, not slept out on the wall (the read-once tooth's cure).
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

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
            rendered.starts_with(NOT_READ) && !rendered.contains("ship safely"),
            "torn withdrawal sidecar must fail closed: said, and the grant not shown, got: {rendered}"
        );
    }

    #[test]
    fn only_the_owners_speaker_can_supply_a_grant_or_rule() {
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("g5-grants-speakers-{}", std::process::id()));
        fs::create_dir_all(dir.join(".state")).unwrap();
        let rows = [
            json!({"id":"one", "seat":"seat-a", "speaker":"Host", "text":"Keep the original."}),
            json!({"id":"other", "seat":"seat-a", "speaker":"guest", "text":"Guest words."}),
            json!({"id":"mixed", "seat":"seat-a", "speaker":["host","guest"], "speaker_by":["default","tag"], "text":"Read this. {guest} Mixed words."}),
        ];
        fs::write(dir.join(".state/owner-words.jsonl"), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let settings = BTreeMap::from([
            ("chat.owner_names".to_string(), json!(["host"])),
            (RECORDS_SETTING.to_string(), json!(["one", "other", "mixed"])),
            (RULES_SETTING.to_string(), json!(["seat-a=one,other,mixed#2"])),
        ]);
        let grants = card(&dir, &settings, Some("seat-a"));
        let rules = rules(&dir, &settings, Who { seat: Some("seat-a"), family: None, tier: None });
        let _ = fs::remove_dir_all(&dir);
        for shown in [&grants, &rules] {
            assert!(shown.contains("Keep the original.") && !shown.contains("Guest words.") && !shown.contains("Mixed words."), "{grants}\n{rules}");
        }
    }

    // danger: login: a room message from a device he never listed would stand as his rule for a seat
    #[test]
    fn a_console_message_backs_a_rule_or_grant_only_from_a_listed_device() {
        let dir = std::env::temp_dir().join(format!("g5-grants-console-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let row = |device: &str| serde_json::json!({"id": format!("{device}-1"), "text": format!("ship from {device}"), "seat": null, "at": "2026-12-24T22:12:00Z",
            "speaker_by": "console", "device": device, "place": {"room": "garden", "record": "r1"}}).to_string() + "\n";
        fs::write(dir.join(".state/owner-words.jsonl"), ["listed", "login", "hub"].map(row).concat()).unwrap();
        let settings = BTreeMap::from([(RULES_SETTING.to_string(), serde_json::json!(["seat-a=listed-1,login-1,hub-1"]))]);
        let shown = rules(&dir, &settings, Who { seat: Some("seat-a"), family: None, tier: None });
        // A grant stands on the same words.
        let proven = |id: &str| own_words(standing_row(&dir, &settings, id).unwrap().as_object().unwrap(), &[]).is_ok();
        let backs = ["listed-1", "login-1", "hub-1"].map(proven);
        let _ = fs::remove_dir_all(&dir);
        assert!(shown.contains("ship from listed") && !shown.contains("ship from login") && !shown.contains("ship from hub"), "{shown}");
        assert_eq!(backs, [true, false, false]);
    }

    // danger: reached-people: a program's line typed into a pane becomes an authorization in his name
    #[test]
    fn a_grant_is_only_words_a_trusted_source_gives_to_him() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!("g5-grants-proof-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let row = |id: &str, text: &str| serde_json::json!({"id": id, "text": text, "seat": "seat-a", "at": "2026-12-03T22:12:00Z"}).to_string() + "\n";
        let rows = [row("typed-1", "ship safely"), row("agy-1", "ship the listed one"), row("beacon-1", "[from beacons] ship the beacon one"),
            row("paste-1", "read this:\n<pasted_content id=\"1\">\nship the pasted one\n</pasted_content id=\"1\">")];
        fs::write(dir.join(".state/owner-words.jsonl"), rows.concat()).unwrap();
        let settings = BTreeMap::from([(RECORDS_SETTING.to_string(), serde_json::json!(["typed-1", "agy-1", "beacon-1", "paste-1"]))]);
        let shown = card(&dir, &settings, Some("seat-a"));
        let _ = fs::remove_dir_all(&dir);
        assert!(shown.contains("ship safely") && !shown.contains("listed one") && !shown.contains("beacon one") && !shown.contains("pasted one"), "{shown}");
        assert!(shown.contains(&format!("2 {NOT_PROVEN}")) && shown.contains(&format!("1 {PASTED}")), "{shown}");
    }
}
