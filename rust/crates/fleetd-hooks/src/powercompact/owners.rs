
use fleetd_infra::filecache::FileStamp;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::heap::Reading;
use serde_json::{json, Map, Value};

use super::replies::{self, Reply};
use super::{owners_path, write_text};
use crate::facts::truthy;
use crate::settle::owner_provenance::{machine_words, Ledgers, OWNER_PROMPT_SOURCES};

const OWNERS_V: i64 = 1;
const REPLY_V: i64 = 4;
/// The bytes at the head and before the resume point whose digest proves the transcript was only appended to since.
const OWNERS_PROBE: u64 = 256;
use fleetd_infra::transcript::{manifest_cut_start, MANIFEST_CUT_BYTES, MAX_ANCHOR_BYTES};
/// One owner word as a carry holds it (`_owner_item`).
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerWord {
    pub id: String,
    pub ts: String,
    pub text: String,
    pub family: String,
    pub is_correction: bool,
    pub reply: Reply,
}

impl OwnerWord {
    pub fn to_json(&self) -> Value {
        let mut row = json!({"id": self.id, "ts": self.ts, "text": self.text, "family": self.family, "is_correction": self.is_correction});
        if let Some(reply) = self.reply.to_json() {
            row["reply"] = reply;
        }
        row
    }

    pub fn of_row(row: &Value) -> Option<Self> {
        let m = row.as_object()?;
        Some(OwnerWord {
            id: py_str(m.get("id"), "?"),
            ts: py_str(m.get("ts"), ""),
            text: py_str(m.get("text"), ""),
            family: py_str(m.get("family"), "claude"),
            is_correction: m.get("is_correction").is_some_and(truthy),
            reply: Reply::of_json(m.get("reply")),
        })
    }
}

/// `str(value)` of a JSON value as Python prints it in an f-string, `default` when absent.
pub fn py_str(v: Option<&Value>, default: &str) -> String {
    match v {
        None => default.to_string(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(Value::Number(n)) => n.as_f64().filter(|_| n.is_f64()).map_or_else(|| n.to_string(), fleetd_infra::pyjson::float_repr),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// The owner words already taken, by both keys `distinct_owner_words` merges on: one per named id (a row with no id,
/// or `of_row`'s "?", is never merged by id), then one per (time, words with whitespace folded) (a row with no time is
/// never merged by its words).
#[derive(Default)]
pub(super) struct Taken {
    ids: BTreeSet<String>,
    said: BTreeSet<(String, String)>,
}

impl Taken {
    pub(super) fn take(&mut self, w: &OwnerWord) -> bool {
        let named = !w.id.is_empty() && w.id != "?";
        let said = (!w.ts.is_empty()).then(|| (w.ts.clone(), w.text.split_whitespace().collect::<Vec<_>>().join(" ")));
        if (named && self.ids.contains(&w.id)) || said.as_ref().is_some_and(|k| self.said.contains(k)) {
            return false;
        }
        if named {
            self.ids.insert(w.id.clone());
        }
        if let Some(k) = said {
            self.said.insert(k);
        }
        true
    }
}

/// `distinct_owner_words`: `words` (oldest first) with each owner word once, its first row kept. Claude Code logs a
/// message a compaction keeps a second time past the boundary.
pub fn distinct(words: impl IntoIterator<Item = OwnerWord>) -> Vec<OwnerWord> {
    let mut taken = Taken::default();
    words.into_iter().filter(|w| taken.take(w)).collect()
}

/// Whether a saved row holds what a program typed: an earlier reader saved it as his, and it stays in the record marked.
fn typed_by_a_program(row: &Value) -> bool {
    row.get("machine") == Some(&Value::Bool(true)) || row.get("text").and_then(Value::as_str).is_some_and(machine_words)
}

/// Saved rows (oldest first) as the words a carry renders, newest first, each once, his own only.
fn newest_first(rows: &[Value]) -> Vec<OwnerWord> {
    let mut words = distinct(rows.iter().filter(|r| !typed_by_a_program(r)).filter_map(OwnerWord::of_row));
    words.reverse();
    words
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `_CORRECTION_RE.search(text)`: `\b(?:don't|do not|never|stop|instead|correction|actually|must not|wrong|no,)\b`, any case.
pub fn is_correction(text: &str) -> bool {
    const WORDS: [&str; 10] = ["don't", "do not", "never", "stop", "instead", "correction", "actually", "must not", "wrong", "no,"];
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        if i > 0 && is_word_char(chars[i - 1]) {
            continue;
        }
        for word in WORDS {
            let w: Vec<char> = word.chars().collect();
            if i + w.len() > chars.len() || !chars[i..i + w.len()].iter().zip(&w).all(|(a, b)| a.to_lowercase().eq(std::iter::once(*b))) {
                continue;
            }
            let last_word = is_word_char(w[w.len() - 1]);
            let next_word = chars.get(i + w.len()).is_some_and(|c| is_word_char(*c));
            if last_word != next_word {
                return true;
            }
        }
    }
    false
}


fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

type DigestSet = Option<Arc<BTreeSet<String>>>;

struct TypedInjectionEntry {
    stamp: FileStamp,
    self_written: bool,
    digests: DigestSet,
    approx_bytes: u64,
}

const RESUME_CACHE_CAP: usize = 16;

static TYPED_INJECTION_CACHE: OnceLock<Mutex<Vec<(PathBuf, TypedInjectionEntry)>>> = OnceLock::new();

fn typed_injection_cache() -> &'static Mutex<Vec<(PathBuf, TypedInjectionEntry)>> {
    TYPED_INJECTION_CACHE.get_or_init(Default::default)
}

fn approx_digests_bytes(path: &Path, digests: &DigestSet) -> u64 {
    let entries_b = digests
        .as_ref()
        .map_or(0u64, |set| set.iter().map(|s| s.len() as u64 + 32).sum());
    (path.as_os_str().len() as u64).saturating_add(128).saturating_add(entries_b)
}

pub(super) fn seed_typed_injection_digests(path: &Path, stamp: FileStamp, digests: DigestSet) {
    let approx_bytes = approx_digests_bytes(path, &digests);
    let mut held = typed_injection_cache().lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(
        &mut held,
        RESUME_CACHE_CAP,
        (path.to_path_buf(), TypedInjectionEntry { stamp, self_written: true, digests, approx_bytes }),
        |a, b| a.0 == b.0,
    );
}

pub(super) fn evict_typed_injection_digests(path: &Path) {
    if let Some(cache) = TYPED_INJECTION_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

/// `resumeturn.typed_injection_digests()` over `<global>/.state/resumeturn.json`: every typed injection's digest, each
/// validated (text, generation, digest == sha256(text)). None is UNKNOWN: a store that does not read proves nothing.
fn typed_injection_digests(global_dir: &Path) -> DigestSet {
    let path = global_dir.join(".state").join("resumeturn.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_typed_injection_digests(&path);
            return Some(Arc::new(BTreeSet::new()));
        }
        _ => {
            evict_typed_injection_digests(&path);
            return None;
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let settled = stamp.settled();
    {
        let mut held = typed_injection_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held
            .iter()
            .position(|(p, e)| p == &path && e.stamp == stamp && (e.self_written || settled))
        {
            let val = held[pos].1.digests.clone();
            fleetd_infra::filecache::touch(&mut held, pos);
            return val;
        }
    }
    let parsed = parse_typed_injection_digests(&path);
    if settled && fs::symlink_metadata(&path).is_ok_and(|post| post.file_type().is_file() && FileStamp::from_meta(&post) == stamp) {
        let approx_bytes = approx_digests_bytes(&path, &parsed);
        let mut held = typed_injection_cache().lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(
            &mut held,
            RESUME_CACHE_CAP,
            (path, TypedInjectionEntry { stamp, self_written: false, digests: parsed.clone(), approx_bytes }),
            |a, b| a.0 == b.0,
        );
    }
    parsed
}

pub(super) fn extract_typed_injection_digests(entries: &Map<String, Value>) -> Option<Arc<BTreeSet<String>>> {
    let mut found = BTreeSet::new();
    let typed = |inj: &Value| -> Option<String> {
        let text = inj.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())?;
        inj.get("generation").and_then(Value::as_str).filter(|g| !g.is_empty())?;
        let digest = inj.get("digest").and_then(Value::as_str)?;
        (digest == sha256_hex(text.as_bytes())).then(|| digest.to_string())
    };
    for entry in entries.values() {
        let entry = entry.as_object()?;
        let empty = Map::new();
        let history = match entry.get("typed_injections") {
            None => &empty,
            Some(Value::Object(m)) => m,
            Some(_) => return None,
        };
        for (generation, inj) in history {
            let digest = typed(inj)?;
            if inj.get("generation").and_then(Value::as_str) != Some(generation.as_str()) {
                return None;
            }
            found.insert(digest);
        }
        if let Some(inj) = entry.get("injection") {
            let digest = typed(inj)?;
            let generation = inj.get("generation").and_then(Value::as_str)?;
            if let Some(original) = history.get(generation) {
                if ["generation", "session", "handle", "text", "digest", "adapter", "pids"].iter().any(|k| original.get(*k) != inj.get(*k)) {
                    return None;
                }
            }
            found.insert(digest);
        }
    }
    Some(Arc::new(found))
}

fn parse_typed_injection_digests(path: &Path) -> Option<Arc<BTreeSet<String>>> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Arc::new(BTreeSet::new())),
        Err(_) => return None,
    };
    let Ok(Value::Object(entries)) = fleetd_infra::json::decode::<Value>(&bytes) else { return None };
    extract_typed_injection_digests(&entries)
}

fn extract_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => (!s.trim().is_empty()).then(|| s.clone()),
        Value::Array(arr) if !arr.is_empty() => {
            let mut texts = Vec::new();
            for item in arr {
                let obj = item.as_object()?;
                match obj.get("type").and_then(Value::as_str)? {
                    "text" => texts.push(obj.get("text").and_then(Value::as_str)?),
                    "image" => {}
                    _ => return None,
                }
            }
            let joined = texts.join("\n");
            (!joined.trim().is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// The words of a transcript record the owner typed into the seat's own pane, else None: the strict reader the carry's
/// owner words use, shared with the aftlog's reading (crate::aftlog).
pub(crate) fn owner_words_of(record: &Map<String, Value>) -> Option<String> {
    passes_owner_provenance(record).or_else(|| passes_agy_owner_provenance(record))
}

fn passes_agy_owner_provenance(record: &Map<String, Value>) -> Option<String> {
    if record.get("type").and_then(Value::as_str) != Some("USER_INPUT")
        || record.get("source").and_then(Value::as_str) != Some("USER_EXPLICIT")
    {
        return None;
    }
    let content = record.get("content").and_then(Value::as_str)?;
    let words = crate::adapters::extract_user_request_words(content);
    (!words.trim().is_empty() && !machine_words(&words)).then_some(words)
}

fn passes_owner_provenance(record: &Map<String, Value>) -> Option<String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str);
    if text("turnOrigin") != Some("human") || text("type") != Some("user") {
        return None;
    }
    for k in ["isSidechain", "isMeta", "isCompactSummary", "isSynthetic"] {
        if record.get(k).is_some_and(|v| !v.is_boolean() || truthy(v)) {
            return None;
        }
    }
    if record.get("agentId").is_some_and(truthy) || record.get("agent_id").is_some_and(truthy) || record.contains_key("toolUseResult") {
        return None;
    }
    if record.get("origin").and_then(Value::as_object)?.get("kind").and_then(Value::as_str) != Some("human") {
        return None;
    }
    if !OWNER_PROMPT_SOURCES.contains(&text("promptSource")?) || text("sessionId")?.is_empty() || text("promptId")?.is_empty() {
        return None;
    }
    let msg = record.get("message").and_then(Value::as_object)?;
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let words = extract_text(msg.get("content"))?;
    (!machine_words(&words)).then_some(words)
}

/// `ownerwords.owner_row` over many records of one read: the resume-turn store is read once, not per record, and the
/// estate's settings (the first-turn templates fleet's upkeep text is recognised by) once, when a word first asks.
pub struct OwnerReader {
    sent: OnceLock<BTreeSet<String>>,
    typed: Option<Arc<BTreeSet<String>>>,
    global_dir: PathBuf,
    settings: OnceLock<std::collections::BTreeMap<String, Value>>,
}

/// One qualified owner row: (id, at, text, family).
struct OwnerRow(String, String, String, &'static str);

impl OwnerReader {
    pub fn new(global_dir: &Path) -> Self {
        OwnerReader { sent: OnceLock::new(), typed: typed_injection_digests(global_dir), global_dir: global_dir.to_path_buf(), settings: OnceLock::new() }
    }

    /// Whether the resume-turn store reads: without it every word is refused, which proves none was there.
    pub(super) fn readable(&self) -> bool {
        self.typed.is_some()
    }

    fn settings(&self) -> &std::collections::BTreeMap<String, Value> {
        self.settings.get_or_init(|| crate::facts::load_effective_settings(&self.global_dir))
    }

    /// `carry.check_reply_chars`: how long a text is before it answers ([`replies::answers`]).
    pub(super) fn reply_chars(&self) -> usize {
        self.settings()
            .get(replies::CHARS_SETTING)
            .filter(|v| !v.is_boolean())
            .or_else(|| crate::facts::catalog_default(replies::CHARS_SETTING))
            .and_then(Value::as_u64)
            .map_or(400, |n| n as usize)
    }

    /// [`replies::MARKS_SETTING`]: the newest words whose reply state is looked for when their row has none.
    fn reply_marks(&self) -> usize {
        self.settings
            .get_or_init(|| crate::facts::load_effective_settings(&self.global_dir))
            .get(replies::MARKS_SETTING)
            .and_then(Value::as_i64)
            .or_else(|| crate::facts::catalog_default(replies::MARKS_SETTING).and_then(Value::as_i64))
            .map_or(64, |n| n.max(0) as usize)
    }

    /// `punt._fleet_typed`: Some(true) fleet typed it, None UNKNOWN (an unreadable resume-turn store), Some(false) neither.
    pub(super) fn fleet_typed(&self, text: &str) -> Option<bool> {
        // The one upkeep reader the owner-words record uses too.
        if crate::settle::owner_provenance::upkeep_prompt(text, self.settings()) {
            return Some(true);
        }
        let typed = self.typed.as_ref()?;
        let folded: Vec<&str> = text.split(is_py_space).filter(|w| !w.is_empty()).collect();
        Some([sha256_hex(text.as_bytes()), sha256_hex(folded.join(" ").as_bytes())].iter().any(|d| typed.contains(d)))
    }

    /// Does fleet's own typed record (panetyped.jsonl) explain these words: a send into the session's pane, or the
    /// first turn a start put on its argv? The owner-words record asks the same.
    fn sent(&self, text: &str, at: &str, session: Option<&str>) -> bool {
        let settings = self.settings.get_or_init(|| crate::facts::load_effective_settings(&self.global_dir));
        let ledgers = Ledgers::new(&self.global_dir, settings);
        ledgers.sent_words(self.sent.get_or_init(|| ledgers.sent_digests()), text, at, session)
    }

    fn owner_row(&self, record: &Map<String, Value>) -> Option<OwnerRow> {
        match record.get("type").and_then(Value::as_str) {
            Some("attachment") => return self.delivered_owner(record),
            Some("USER_INPUT") => {
                let text = passes_agy_owner_provenance(record)?;
                if self.fleet_typed(&text) != Some(false) {
                    return None;
                }
                let id = record
                    .get("step_index")
                    .filter(|v| !v.is_boolean())
                    .and_then(|v| {
                        v.as_i64()
                            .map(|n| format!("step-{n}"))
                            .or_else(|| v.as_u64().map(|n| format!("step-{n}")))
                    })
                    .unwrap_or_default();
                let at = record.get("created_at").and_then(Value::as_str).unwrap_or("").to_string();
                return Some(OwnerRow(id, at, text, "agy"));
            }
            _ => {}
        }
        let text = passes_owner_provenance(record)?;
        if self.fleet_typed(&text) != Some(false) {
            return None;
        }
        let field = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let id = field("uuid").or_else(|| field("promptId")).unwrap_or_default();
        let at = record.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string();
        if self.sent(&text, &at, record.get("sessionId").and_then(Value::as_str)) {
            return None;
        }
        Some(OwnerRow(id, at, text, "claude"))
    }

    /// `punt._delivered_owner`: a message typed while a turn ran, as its queued_command attachment.
    fn delivered_owner(&self, d: &Map<String, Value>) -> Option<OwnerRow> {
        if d.get("isSidechain") != Some(&Value::Bool(false)) {
            return None;
        }
        let session = d.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        if ["agentId", "agent_id", "isMeta", "isSynthetic", "isCompactSummary"].iter().any(|k| d.get(*k).is_some_and(truthy)) {
            return None;
        }
        let att = d.get("attachment").and_then(Value::as_object)?;
        if att.get("type").and_then(Value::as_str) != Some("queued_command")
            || att.get("commandMode").and_then(Value::as_str) != Some("prompt")
            || att.get("humanTurn") != Some(&Value::Bool(true))
            || att.get("origin") != Some(&json!({"kind": "human"}))
            || att.get("isMeta").is_some_and(truthy)
        {
            return None;
        }
        let str_of = |m: &Map<String, Value>, k: &str| m.get(k).filter(|v| truthy(v)).and_then(Value::as_str).map(str::to_string);
        let ident = str_of(att, "delivery_id").or_else(|| str_of(d, "uuid")).filter(|s| !s.is_empty())?;
        let stamp = match att.get("timestamp").filter(|v| truthy(v)).or_else(|| d.get("timestamp")) {
            Some(Value::String(s)) => s.clone(),
            _ => return None,
        };
        let prompt = att.get("prompt").cloned().unwrap_or(Value::Null);
        let shaped = json!({
            "type": "user", "isSidechain": false, "sessionId": session, "promptId": ident, "timestamp": stamp,
            "origin": {"kind": "human"}, "promptSource": "queued", "turnOrigin": "human",
            "message": {"role": "user", "content": prompt},
        });
        let checked = passes_owner_provenance(shaped.as_object()?)?;
        if self.fleet_typed(&checked) != Some(false) || self.sent(&checked, &stamp, Some(session)) {
            return None;
        }
        let text = match &prompt {
            Value::String(s) => s.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_object)
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        (!text.trim().is_empty()).then_some(OwnerRow(ident, stamp, text, "claude"))
    }

    /// `owner_row` then `_owner_item` for one transcript line: None when it holds no owner word.
    pub fn word(&self, line: &str) -> Option<OwnerWord> {
        if !line.contains("\"human\"") && !line.contains("\"USER_EXPLICIT\"") {
            return None;
        }
        let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) else { return None };
        let OwnerRow(id, ts, text, family) = self.owner_row(&rec)?;
        // A message typed while a turn ran is its attachment record; only a Claude transcript's replies are read.
        let reply = match rec.get("type").and_then(Value::as_str) {
            _ if family != "claude" => Reply::Unread { why: format!("{family} replies are not read") },
            kind => Reply::Awaiting { mid: kind == Some("attachment") },
        };
        (!text.trim().is_empty()).then(|| OwnerWord { is_correction: is_correction(&text), id, ts, text, family: family.into(), reply })
    }
}

/// `_owner_rows_from`: `words` (oldest first) with the owner words in `lines` appended and each one's reply brought up to
/// date ([`replies::observe`]), and the bytes consumed. Only whole lines are consumed; with `limit` the read stops at the
/// first line end at or past that many bytes.
pub fn rows_from(lines: &mut impl BufRead, reader: &OwnerReader, limit: Option<u64>, words: Vec<OwnerWord>) -> (Vec<OwnerWord>, u64) {
    rows_from_with_watch(lines, reader, limit, words, replies::TurnWatch::default())
}

fn rows_from_with_watch(
    lines: &mut impl BufRead,
    reader: &OwnerReader,
    limit: Option<u64>,
    mut words: Vec<OwnerWord>,
    mut watch: replies::TurnWatch,
) -> (Vec<OwnerWord>, u64) {
    let (mut used, mut buf) = (0u64, Vec::new());
    while limit.is_none_or(|l| used < l) {
        buf.clear();
        match lines.read_until(b'\n', &mut buf) {
            Ok(n) if n > 0 && buf.ends_with(b"\n") => used += n as u64,
            _ => break,
        }
        let Ok(text) = std::str::from_utf8(&buf) else { continue };
        watch.observe(reader, text, &mut words);
    }
    (words, used)
}

/// The most transcript bytes one look for missing reply states reads back from the saved offset.
const BACKFILL_MAX_BYTES: u64 = 1 << 30;
const BACKFILL_FIRST_BYTES: u64 = 16 << 20;
/// Upper bound for one-time stale `NoReply` repair when `saved_reply_v < REPLY_V`: busy seats write ~15-20 MiB/hour,
/// so a 3h reply window spans ~55 MiB; 128 MiB repairs all active seats without rescanning multi-GB histories for month-old rows.
const RECHECK_NO_REPLY_MAX_BYTES: u64 = 128 << 20;

/// Bring saved rows (oldest first) up to this reader: mark what a program typed, and give each of the newest words with no reply state the one the transcript before `upto` shows.
fn bring_up(fh: &mut File, upto: u64, rows: &mut [Value], reader: &OwnerReader, saved_reply_v: i64) -> bool {
    let stale_no_reply = saved_reply_v < REPLY_V;
    let mut changed = stale_no_reply;
    for row in rows.iter_mut() {
        if row.get("machine").is_none() && typed_by_a_program(row) {
            row["machine"] = Value::Bool(true);
            changed = true;
        }
    }
    let id = |row: &Value| row.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    let newest_marked: Vec<&Value> = rows.iter().rev().filter(|r| !typed_by_a_program(r)).take(reader.reply_marks()).collect();
    let stateless: BTreeSet<String> = newest_marked
        .iter()
        .filter(|r| OwnerWord::of_row(r).is_some_and(|w| w.reply == Reply::Unmarked && w.family == "claude"))
        .map(|r| id(r))
        .collect();
    let recheck_none: BTreeSet<String> = if stale_no_reply {
        newest_marked
            .iter()
            .filter(|r| OwnerWord::of_row(r).is_some_and(|w| w.reply == Reply::NoReply && w.family == "claude"))
            .map(|r| id(r))
            .collect()
    } else {
        BTreeSet::new()
    };
    let mut wanted = stateless.clone();
    wanted.extend(recheck_none.iter().cloned());
    if wanted.is_empty() {
        return changed;
    }
    let mut span = BACKFILL_FIRST_BYTES;
    let found = loop {
        let start = upto.saturating_sub(span);
        if fh.seek(SeekFrom::Start(start)).is_err() {
            return changed;
        }
        let (words, _) = rows_from_with_watch(
            &mut BufReader::with_capacity(1 << 20, (&mut *fh).take(upto - start)),
            reader,
            None,
            Vec::new(),
            replies::TurnWatch::for_backfill(),
        );
        let found: BTreeMap<String, Reply> = words.into_iter().filter(|w| wanted.contains(&w.id)).map(|w| (w.id, w.reply)).collect();
        // Expand up to RECHECK_NO_REPLY_MAX_BYTES (128 MiB) for one-time stale NoReply repair, and up to
        // BACKFILL_MAX_BYTES (1 GiB) when stateless rows are still missing.
        let stateless_done = stateless.iter().all(|w| found.contains_key(w));
        let recheck_done = recheck_none.iter().all(|w| found.contains_key(w)) || span >= RECHECK_NO_REPLY_MAX_BYTES;
        if found.len() == wanted.len() || (stateless_done && recheck_done) || start == 0 || span >= BACKFILL_MAX_BYTES {
            break found;
        }
        let next = span.saturating_mul(4);
        span = if stateless_done { next.min(RECHECK_NO_REPLY_MAX_BYTES) } else { next.min(BACKFILL_MAX_BYTES) };
    };
    for row in rows.iter_mut().filter(|r| wanted.contains(&id(r))) {
        let rid = id(row);
        let state = match found.get(&rid) {
            Some(s) => Some(s.clone()),
            None if stateless.contains(&rid) => Some(Reply::Unread { why: "before the part of the transcript read".into() }),
            None => None,
        };
        if let Some(value) = state.and_then(|s| s.to_json()) {
            row["reply"] = value;
            changed = true;
        }
    }
    changed
}

/// The reply states an earlier session's record holds, by message id, brought up to its transcript as it is now.
pub(super) fn states_of(global_dir: &Path, session: &str, reader: &OwnerReader) -> BTreeMap<String, Reply> {
    let Some(path) = load_owners_doc(&owners_path(global_dir, session)).and_then(|d| d.path.clone()) else { return BTreeMap::new() };
    let Ok(meta) = fs::metadata(&path) else { return BTreeMap::new() };
    let snap = capture(global_dir, &path, Some((meta.len(), meta.ino(), meta.dev())), session, reader);
    snap.words.into_iter().map(|w| (w.id, w.reply)).collect()
}

/// `_probe`: the digest of the transcript's head and of the bytes just before `offset`.
fn probe(fh: &mut File, offset: u64) -> Option<String> {
    let mut head = vec![0u8; OWNERS_PROBE.min(offset) as usize];
    fh.seek(SeekFrom::Start(0)).ok()?;
    fh.read_exact(&mut head).ok()?;
    let start = offset.saturating_sub(OWNERS_PROBE);
    let mut before = vec![0u8; (offset - start) as usize];
    fh.seek(SeekFrom::Start(start)).ok()?;
    fh.read_exact(&mut before).ok()?;
    head.push(0);
    head.extend_from_slice(&before);
    Some(sha256_hex(&head))
}

/// Bounded LRU stat-keyed cache of parsed `<session>.owners.json` files.
const OWNERS_FILE_CACHE_CAP: usize = 256;
/// Maximum distance behind a saved `.owners.json` offset that `capture` will scan to prove
/// `[line_cut..saved_offset]` contains zero owner words before falling back to a full scan.
const MAX_BACKTRACK_BYTES: u64 = 16 << 20;

struct CachedOwnersDoc {
    v: Option<i64>,
    reply_v: Option<i64>,
    path: Option<String>,
    family: Option<String>,
    dev: Option<u64>,
    ino: Option<u64>,
    offset: Option<u64>,
    probe: Option<String>,
    rows: Option<Vec<Value>>,
    newest: Vec<OwnerWord>,
    approx_bytes: u64,
}

type OwnersCacheEntry = (PathBuf, FileStamp, Arc<CachedOwnersDoc>);

static OWNERS_FILE_CACHE: OnceLock<Mutex<Vec<OwnersCacheEntry>>> = OnceLock::new();

fn owners_file_cache() -> &'static Mutex<Vec<OwnersCacheEntry>> {
    OWNERS_FILE_CACHE.get_or_init(Default::default)
}

/// Bounded LRU stat-keyed cache of parsed Devin ATIF-v1.7 user steps `(id, ts, text)`.
const DEVIN_ATIF_CACHE_CAP: usize = 32;
/// Head and tail bytes hashed to validate a cached Devin ATIF file inside the 2 s racy window.
const DEVIN_ATIF_PROBE_BYTES: usize = 64;

type DevinAtifSteps = Arc<Vec<(String, String, String)>>;

struct CachedDevinAtif {
    stamp: FileStamp,
    probe: String,
    steps: DevinAtifSteps,
    approx_bytes: u64,
}

static DEVIN_ATIF_CACHE: OnceLock<Mutex<Vec<(PathBuf, CachedDevinAtif)>>> = OnceLock::new();

fn devin_atif_cache() -> &'static Mutex<Vec<(PathBuf, CachedDevinAtif)>> {
    DEVIN_ATIF_CACHE.get_or_init(Default::default)
}

fn atif_probe_from_bytes(raw: &[u8]) -> String {
    let head = &raw[..raw.len().min(DEVIN_ATIF_PROBE_BYTES)];
    let tail_start = raw.len().saturating_sub(DEVIN_ATIF_PROBE_BYTES);
    let tail = &raw[tail_start..];
    let mut buf = Vec::with_capacity(head.len() + 1 + tail.len());
    buf.extend_from_slice(head);
    buf.push(0);
    buf.extend_from_slice(tail);
    sha256_hex(&buf)
}

fn verify_atif_probe(path: &Path, expected_stamp: FileStamp, expected_probe: &str) -> bool {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: racy-window probe error returns false so caller falls through to full read_bounded
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        return false;
    };
    let Ok(fmeta) = fh.metadata() else {
        return false;
    };
    if !fmeta.is_file() || FileStamp::from_meta(&fmeta) != expected_stamp {
        return false;
    }
    let len = fmeta.len();
    let head_len = (DEVIN_ATIF_PROBE_BYTES as u64).min(len) as usize;
    let mut head = vec![0u8; head_len];
    if head_len > 0 && fh.read_exact(&mut head).is_err() {
        return false;
    }
    let tail_start = len.saturating_sub(DEVIN_ATIF_PROBE_BYTES as u64);
    let tail_len = (len - tail_start) as usize;
    let mut tail = vec![0u8; tail_len];
    if tail_len > 0 && (fh.seek(SeekFrom::Start(tail_start)).is_err() || fh.read_exact(&mut tail).is_err()) {
        return false;
    }
    let mut buf = Vec::with_capacity(head.len() + 1 + tail.len());
    buf.extend_from_slice(&head);
    buf.push(0);
    buf.extend_from_slice(&tail);
    sha256_hex(&buf) == expected_probe
}

fn devin_atif_user_steps(path: &Path) -> Option<DevinAtifSteps> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            if let Some(c) = DEVIN_ATIF_CACHE.get() {
                c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
            }
            return None;
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let settled = stamp.settled();
    let candidate = {
        let mut held = devin_atif_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
            if settled {
                let steps = Arc::clone(&held[pos].1.steps);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Some(steps);
            }
            Some((held[pos].1.probe.clone(), Arc::clone(&held[pos].1.steps)))
        } else {
            None
        }
    };
    if let Some((expected_probe, steps)) = candidate {
        if verify_atif_probe(path, stamp, &expected_probe) {
            let mut held = devin_atif_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
                fleetd_infra::filecache::touch(&mut held, pos);
            }
            return Some(steps);
        }
    }
    let raw = fleetd_infra::filecache::read_bounded(path, DEVIN_ATIF_MAX_BYTES).ok()?;
    let probe = atif_probe_from_bytes(&raw);
    let mut extracted = Vec::new();
    if let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(&raw) {
        if let Some(steps) = doc.get("steps").and_then(Value::as_array) {
            for step in steps {
                let Some(obj) = step.as_object() else { continue };
                if obj.get("source").and_then(Value::as_str) != Some("user") {
                    continue;
                }
                let tel_source = obj
                    .get("extra")
                    .and_then(Value::as_object)
                    .and_then(|e| e.get("telemetry"))
                    .and_then(Value::as_object)
                    .and_then(|t| t.get("source"))
                    .and_then(Value::as_str);
                if tel_source != Some("user") {
                    continue;
                }
                let Some(text) = extract_text(obj.get("message")) else { continue };
                let id = obj
                    .get("step_id")
                    .filter(|v| !v.is_boolean())
                    .and_then(|v| v.as_i64().map(|n| format!("step-{n}")).or_else(|| v.as_u64().map(|n| format!("step-{n}"))))
                    .unwrap_or_default();
                let ts = obj
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(normalize_utc_stamp)
                    .unwrap_or_default();
                extracted.push((id, ts, text));
            }
        }
    }
    let approx_bytes = (path.as_os_str().len() as u64)
        .saturating_add(probe.capacity() as u64)
        .saturating_add(128)
        .saturating_add(
            extracted
                .iter()
                .map(|(id, ts, text)| (id.capacity() + ts.capacity() + text.capacity() + 72) as u64)
                .sum::<u64>(),
        );
    let steps = Arc::new(extracted);
    if fs::symlink_metadata(path).is_ok_and(|post| post.file_type().is_file() && FileStamp::from_meta(&post) == stamp) {
        let mut held = devin_atif_cache().lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(
            &mut held,
            DEVIN_ATIF_CACHE_CAP,
            (path.to_path_buf(), CachedDevinAtif { stamp, probe, steps: Arc::clone(&steps), approx_bytes }),
            |a, b| a.0 == b.0,
        );
    }
    Some(steps)
}

pub(super) fn census() -> Vec<Reading> {
    let base = Reading::new(
        "hooks.powercompact.owners_files",
        "powercompact/owners.rs:OWNERS_FILE_CACHE",
        "OWNERS_FILE_CACHE_CAP (256) stat-keyed parsed owners.json caches",
    )
    .bound(OWNERS_FILE_CACHE_CAP);
    let owners_reading = match OWNERS_FILE_CACHE.get() {
        Some(m) => base.read(m, |r, held| {
            let bytes: u64 = held
                .iter()
                .map(|(p, _, d)| (p.as_os_str().len() as u64).saturating_add(d.approx_bytes))
                .fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => base.entries(0).bytes(0),
    };
    let typed_base = Reading::new(
        "hooks.powercompact.typed_injections",
        "powercompact/owners.rs:TYPED_INJECTION_CACHE",
        "RESUME_CACHE_CAP (16) stat-keyed resumeturn.json typed-injection digest sets",
    )
    .bound(RESUME_CACHE_CAP);
    let typed_reading = match TYPED_INJECTION_CACHE.get() {
        Some(m) => typed_base.read(m, |r, held| {
            let bytes: u64 = held.iter().map(|(_, e)| e.approx_bytes).fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => typed_base.entries(0).bytes(0),
    };
    let atif_base = Reading::new(
        "hooks.powercompact.devin_atif",
        "powercompact/owners.rs:DEVIN_ATIF_CACHE",
        "DEVIN_ATIF_CACHE_CAP (32) stat+probe-validated Devin ATIF user-step caches",
    )
    .bound(DEVIN_ATIF_CACHE_CAP);
    let atif_reading = match DEVIN_ATIF_CACHE.get() {
        Some(m) => atif_base.read(m, |r, held| {
            let bytes: u64 = held.iter().map(|(_, e)| e.approx_bytes).fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => atif_base.entries(0).bytes(0),
    };
    vec![owners_reading, typed_reading, atif_reading]
}

fn approx_owners_doc_bytes(rows: Option<&[Value]>, newest: &[OwnerWord], raw_len: usize) -> u64 {
    let words_b: u64 = newest
        .iter()
        .map(|w| (w.id.capacity() + w.ts.capacity() + w.text.capacity() + w.family.capacity() + 128) as u64)
        .sum();
    let rows_b = rows.map_or(0, |r| (r.len() * 128) as u64).max(raw_len as u64);
    256u64.saturating_add(words_b).saturating_add(rows_b)
}

fn owners_cache_put(path: PathBuf, stamp: FileStamp, doc: Arc<CachedOwnersDoc>) {
    let mut held = owners_file_cache().lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, _, _)| p != &path);
    while held.len() >= OWNERS_FILE_CACHE_CAP {
        held.remove(0);
    }
    held.push((path, stamp, doc));
}

fn owners_cache_evict(path: &Path) {
    if let Some(c) = OWNERS_FILE_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
    }
}

fn load_owners_doc(cache: &Path) -> Option<Arc<CachedOwnersDoc>> {
    let meta = match fs::symlink_metadata(cache) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            owners_cache_evict(cache);
            return None;
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    {
        let mut held = owners_file_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == cache && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            return Some(doc);
        }
    }
    let bytes = match fleetd_infra::fs::read_regular(cache) {
        Ok(b) => b,
        Err(_) => {
            owners_cache_evict(cache);
            return None;
        }
    };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else {
        owners_cache_evict(cache);
        return None;
    };
    let Some(m) = doc.as_object() else {
        owners_cache_evict(cache);
        return None;
    };
    let v = m.get("v").and_then(Value::as_i64);
    let rows = m.get("rows").and_then(Value::as_array).cloned();
    let newest = if v == Some(OWNERS_V) {
        newest_first(rows.as_deref().unwrap_or(&[]))
    } else {
        Vec::new()
    };
    let approx_bytes = approx_owners_doc_bytes(rows.as_deref(), &newest, bytes.len());
    let cached = Arc::new(CachedOwnersDoc {
        v,
        reply_v: m.get("reply_v").and_then(Value::as_i64),
        path: m.get("path").and_then(Value::as_str).map(str::to_owned),
        family: m.get("family").and_then(Value::as_str).map(str::to_owned),
        dev: m.get("dev").and_then(Value::as_u64),
        ino: m.get("ino").and_then(Value::as_u64),
        offset: m.get("offset").and_then(Value::as_u64),
        probe: m.get("probe").and_then(Value::as_str).map(str::to_owned),
        rows,
        newest,
        approx_bytes,
    });
    if fs::symlink_metadata(cache).is_ok_and(|post| post.file_type().is_file() && FileStamp::from_meta(&post) == stamp) {
        owners_cache_put(cache.to_path_buf(), stamp, Arc::clone(&cached));
    }
    Some(cached)
}

/// `_owners_resume`: the saved read (offset, rows oldest first) when it still describes this transcript's head.
fn resume(cache: &Path, path: &str, meta: &fs::Metadata, fh: &mut File) -> Option<(u64, Vec<Value>)> {
    let doc = load_owners_doc(cache)?;
    if doc.v != Some(OWNERS_V)
        || doc.path.as_deref() != Some(path)
        || !matches!(doc.family.as_deref(), Some("claude" | "agy" | "devin"))
        || doc.dev != Some(meta.dev())
        || doc.ino != Some(meta.ino())
    {
        return None;
    }
    let offset = doc.offset.filter(|o| *o <= meta.len())?;
    let rows = doc.rows.as_ref()?.clone();
    (doc.probe.as_deref() == Some(probe(fh, offset)?.as_str())).then_some((offset, rows))
}

/// `_save_owner_cache`: publish only complete rows, atomically; a cache failure does not invalidate the read.
fn save(cache: &Path, path: &str, meta: &fs::Metadata, session: &str, offset: u64, fh: &mut File, rows: &[Value]) {
    let Some(digest) = probe(fh, offset) else { return };
    let doc_family = rows
        .iter()
        .find_map(|r| r.get("family").and_then(Value::as_str))
        .filter(|f| matches!(*f, "claude" | "agy" | "devin"))
        .unwrap_or("claude");
    let doc = json!({"v": OWNERS_V, "reply_v": REPLY_V, "path": path, "dev": meta.dev(), "ino": meta.ino(), "family": doc_family, "sid": session,
                     "offset": offset, "probe": digest, "rows": rows});
    let serialized = fleetd_infra::pyjson::dumps_value(&doc, None, true) + "\n";
    let _ = write_text(cache, &serialized);
    if let Ok(post) = fs::symlink_metadata(cache) {
        if post.file_type().is_file() {
            let newest = newest_first(rows);
            let rows_vec = rows.to_vec();
            let approx_bytes = approx_owners_doc_bytes(Some(&rows_vec), &newest, serialized.len());
            owners_cache_put(
                cache.to_path_buf(),
                FileStamp::from_meta(&post),
                Arc::new(CachedOwnersDoc {
                    v: Some(OWNERS_V),
                    reply_v: Some(REPLY_V),
                    path: Some(path.to_owned()),
                    family: Some(doc_family.to_owned()),
                    dev: Some(meta.dev()),
                    ino: Some(meta.ino()),
                    offset: Some(offset),
                    probe: Some(digest),
                    rows: Some(rows_vec),
                    newest,
                    approx_bytes,
                }),
            );
        }
    }
}

/// The transcript bytes a read of `session`'s owner words has yet to take: past the saved read when it still describes
/// this transcript, else the whole file.
pub fn unread(global_dir: &Path, session: &str, transcript: &str, meta: &fs::Metadata) -> u64 {
    if !meta.is_file() {
        return meta.len();
    }
    // fail-open-allow: the harness's own transcript, as capture opens it; unread, the whole file is owed
    let Ok(mut fh) = File::open(transcript) else { return meta.len() };
    let offset = resume(&owners_path(global_dir, session), transcript, meta, &mut fh).map_or(0, |(o, _)| o);
    meta.len().saturating_sub(offset)
}

/// `cached_owner_words`: the words the last read of this session saved, newest first, with no transcript read.
pub fn cached(global_dir: &Path, session: &str) -> Vec<OwnerWord> {
    cached_opt(global_dir, session).unwrap_or_default()
}

/// Same as [`cached`], distinguishing an unreadable or missing v1 cache (`None`) from a valid empty one (`Some([])`).
pub(super) fn cached_opt(global_dir: &Path, session: &str) -> Option<Vec<OwnerWord>> {
    let doc = load_owners_doc(&owners_path(global_dir, session))?;
    (doc.v == Some(OWNERS_V)).then(|| doc.newest.clone())
}

/// Locate the byte offset immediately after the last newline at or before `cut` (scanning at most `MAX_ANCHOR_BYTES`).
fn line_end_at_or_before(fh: &mut File, cut: u64) -> Option<u64> {
    if cut == 0 {
        return Some(0);
    }
    let mut back = MANIFEST_CUT_BYTES;
    loop {
        let start = cut.saturating_sub(back);
        let len = usize::try_from(cut - start).ok()?;
        let mut buf = vec![0u8; len];
        fh.seek(SeekFrom::Start(start)).ok()?;
        fh.read_exact(&mut buf).ok()?;
        if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
            return Some(start + pos as u64 + 1);
        }
        if start == 0 {
            return Some(0);
        }
        if back >= MAX_ANCHOR_BYTES {
            return None;
        }
        back = back.saturating_mul(4).min(MAX_ANCHOR_BYTES);
    }
}

/// The witnessed cut of one fold: the transcript's length at PreCompact, its append cursor and the owner words through it.
pub struct Snapshot {
    pub cut: u64,
    pub cursor: Option<Value>,
    /// Newest first.
    pub words: Vec<OwnerWord>,
}

/// `_capture_manifest_snapshot`: one descriptor reads the owner rows through `cut` (resuming a saved read that stops at or
/// before it, or proving a slightly-ahead saved read added zero owner words past `cut`), the line-aligned offset and a
/// digest of the bytes before the cut. A transcript that is not the one the PreCompact record positioned (device, inode,
/// no shorter) binds no cursor and carries no words.
pub fn capture(global_dir: &Path, transcript: &str, position: Option<(u64, u64, u64)>, session: &str, reader: &OwnerReader) -> Snapshot {
    let empty = |cut| Snapshot { cut, cursor: None, words: Vec::new() };
    let Some((cut, ino, dev)) = position else { return empty(0) };
    if !fs::metadata(transcript).is_ok_and(|m| m.is_file()) {
        return empty(cut);
    }
    let Ok(mut fh) = File::open(transcript) else { return empty(cut) };
    let Ok(meta) = fh.metadata() else { return empty(cut) };
    if (meta.dev(), meta.ino()) != (dev, ino) || meta.len() < cut || !meta.is_file() {
        return empty(cut);
    }
    let cache = owners_path(global_dir, session);
    let saved_reply_v = load_owners_doc(&cache).and_then(|d| d.reply_v).unwrap_or(0);
    let resumed = resume(&cache, transcript, &meta, &mut fh);
    let prior_saved_offset = resumed.as_ref().map(|(o, _)| *o);
    let (mut offset, rows, reused_ahead) = match resumed {
        Some((saved_off, saved_rows)) if saved_off <= cut => (saved_off, saved_rows, false),
        Some((saved_off, saved_rows)) => {
            // Saved `.owners.json` was advanced past `cut` (e.g. a concurrent prompt/fallback publish).
            // Prove `[line_cut .. saved_off]` holds zero owner words instead of rescanning from byte 0.
            let proven = line_end_at_or_before(&mut fh, cut).and_then(|line_cut| {
                let tail_len = saved_off.checked_sub(line_cut)?;
                if tail_len > MAX_BACKTRACK_BYTES {
                    return None;
                }
                fh.seek(SeekFrom::Start(line_cut)).ok()?;
                let (tail_words, tail_used) =
                    rows_from(&mut BufReader::with_capacity(64 << 10, (&mut fh).take(tail_len)), reader, None, Vec::new());
                (tail_words.is_empty() && line_cut + tail_used == saved_off).then_some(line_cut)
            });
            match proven {
                Some(line_cut) => (line_cut, saved_rows, true),
                None => (0, Vec::new(), false),
            }
        }
        None => (0, Vec::new(), false),
    };
    let start_off = offset;
    let (words, used) = if reused_ahead {
        (Vec::new(), 0u64)
    } else {
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            return empty(cut);
        }
        let saved = rows.iter().filter_map(OwnerWord::of_row).collect();
        let (words, used) = rows_from(&mut BufReader::with_capacity(1 << 20, (&mut fh).take(cut - offset)), reader, None, saved);
        offset += used;
        (words, used)
    };
    let start = manifest_cut_start(cut, offset);
    let anchor_len = cut.saturating_sub(start);
    if anchor_len > MAX_ANCHOR_BYTES {
        return empty(cut);
    }
    let mut anchor = vec![0u8; anchor_len as usize];
    if fh.seek(SeekFrom::Start(start)).is_err() || fh.read_exact(&mut anchor).is_err() {
        return empty(cut);
    }
    if offset != start + anchor.iter().rposition(|b| *b == b'\n').map_or(0, |p| p as u64 + 1) {
        return empty(cut);
    }
    // The saved rows with what this read added: new words, and replies to the ones still awaiting one.
    let mut rows: Vec<Value> = if used == 0 { rows } else { distinct(words).iter().map(OwnerWord::to_json).collect() };
    // The file's own generation, else this reader's: a fresh read (no saved offset, or one from byte 0) brings every
    // row up with this reader's generation; a resumed read keeps the file's, so its `NoReply` rows are not re-read
    // until the file says an older generation wrote them.
    let effective_reply_v = if prior_saved_offset.is_none() || (!reused_ahead && start_off == 0) { REPLY_V } else { saved_reply_v };
    let brought_up = bring_up(&mut fh, offset, &mut rows, reader, effective_reply_v);
    let should_save = !reused_ahead
        && (brought_up || ((used > 0 || prior_saved_offset.is_none()) && prior_saved_offset.is_none_or(|prev| offset > prev)));
    if should_save {
        save(&cache, transcript, &meta, session, offset, &mut fh, &rows);
    }
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES && offset > start_off {
        fleetd_infra::fs::fadvise_dontneed_range(&fh, start_off, offset - start_off);
    }
    drop(fh);
    let cursor = json!({"offset": offset, "dev": dev, "ino": ino, "anchor": sha256_hex(&anchor)});
    Snapshot { cut, cursor: Some(cursor), words: newest_first(&rows) }
}

/// Maximum size of a Devin ATIF-v1.7 JSON transcript read for owner words (16 MiB).
const DEVIN_ATIF_MAX_BYTES: u64 = 16 << 20;

fn normalize_utc_stamp(ts: &str) -> String {
    let trimmed = ts.trim();
    trimmed
        .strip_suffix("+00:00")
        .map_or_else(|| trimmed.to_owned(), |prefix| format!("{prefix}Z"))
}

fn is_devin_internal_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("Conversation to summarize:")
        || trimmed.starts_with("Now summarize the conversation above")
        || trimmed.starts_with("You have 1 orchestration message.")
        || (trimmed.starts_with("You have ") && trimmed.contains(" orchestration message"))
}

fn qualify_devin_word(
    reader: &OwnerReader,
    session: &str,
    id: String,
    ts: String,
    text: String,
) -> Option<OwnerWord> {
    if text.trim().is_empty() || machine_words(&text) || is_devin_internal_prompt(&text) {
        return None;
    }
    if reader.fleet_typed(&text) != Some(false) || reader.sent(&text, &ts, Some(session)) {
        return None;
    }
    Some(OwnerWord {
        is_correction: is_correction(&text),
        id,
        ts,
        text,
        family: "devin".into(),
        reply: Reply::Unread { why: "devin replies are not read".into() },
    })
}

/// Read provenance-qualified owner words from a Devin ATIF-v1.7 JSON transcript (`<data>/devin/cli/transcripts/<sid>.json`)
/// and/or its sibling `sessions.db`, merging with any previously saved `<session>.owners.json` rows so words from before a
/// compaction survive Devin's atomic rewrite of the ATIF JSON file, plus earlier sessions of the same seat worktree in
/// `sessions.db`'s `prompt_history` within `carry_days`. Returns newest first.
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_devin(
    global_dir: &Path,
    transcript: Option<&str>,
    store: Option<&Path>,
    worktree: Option<&str>,
    session: &str,
    carry_days: i64,
    now_s: f64,
    reader: &OwnerReader,
) -> Vec<OwnerWord> {
    if session.is_empty() || !reader.readable() {
        return Vec::new();
    }
    let cache = owners_path(global_dir, session);
    let saved_doc = load_owners_doc(&cache);
    let had_cache = saved_doc.as_ref().is_some_and(|d| d.v == Some(OWNERS_V) && d.family.as_deref() == Some("devin"));
    let mut merged: Vec<OwnerWord> = if had_cache {
        saved_doc
            .as_ref()
            .and_then(|d| d.rows.as_ref())
            .into_iter()
            .flatten()
            .filter(|r| !typed_by_a_program(r))
            .filter_map(OwnerWord::of_row)
            .collect()
    } else {
        Vec::new()
    };
    let before_len = merged.len();

    if let Some(path) = transcript.filter(|p| !p.is_empty()) {
        if let Some(steps) = devin_atif_user_steps(Path::new(path)) {
            for (id, ts, text) in steps.iter() {
                if let Some(word) = qualify_devin_word(reader, session, id.clone(), ts.clone(), text.clone()) {
                    merged.push(word);
                }
            }
        }
    }

    let sibling_db = transcript
        .filter(|p| !p.is_empty())
        .and_then(|p| Path::new(p).parent())
        .filter(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("transcripts"))
        .and_then(|dir| dir.parent())
        .map(|root| root.join("sessions.db"))
        .filter(|p| p.is_file());
    let db_path = store.filter(|p| p.is_file()).or(sibling_db.as_deref());
    if let Some(db) = db_path {
        if let Ok(msgs) = fleetd_seats::devinstore::session_user_messages(db, session) {
            for (node_id, ts, text) in msgs {
                if let Some(word) = qualify_devin_word(reader, session, format!("node-{node_id}"), normalize_utc_stamp(&ts), text) {
                    merged.push(word);
                }
            }
        }
    }

    let mut unique = distinct(merged);
    unique.sort_by_cached_key(|w| {
        fleetd_infra::time::UtcTimestamp::parse_rfc3339(&w.ts)
            .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(&w.ts))
            .map_or(0i64, |t| (t.as_unix_f64() * 1000.0) as i64)
    });
    let rows: Vec<Value> = unique.iter().map(OwnerWord::to_json).collect();
    if rows.len() != before_len || (!had_cache && !rows.is_empty()) {
        let doc = json!({
            "v": OWNERS_V,
            "path": transcript.unwrap_or(""),
            "family": "devin",
            "sid": session,
            "rows": rows,
        });
        let serialized = fleetd_infra::pyjson::dumps_value(&doc, None, true) + "\n";
        let _ = write_text(&cache, &serialized);
        owners_cache_evict(&cache);
    }

    if carry_days > 0 {
        if let Some(db) = db_path {
            let cutoff = (now_s as i64).saturating_sub(carry_days.saturating_mul(86_400));
            if let Ok(msgs) = fleetd_seats::devinstore::seat_user_messages(db, session, worktree, cutoff) {
                for (row_sid, pid, ts, text) in msgs {
                    if row_sid == session {
                        continue;
                    }
                    if let Some(word) = qualify_devin_word(
                        reader,
                        &row_sid,
                        format!("prompt-{row_sid}-{pid}"),
                        normalize_utc_stamp(&ts),
                        text,
                    ) {
                        unique.push(word);
                    }
                }
                unique = distinct(unique);
                unique.sort_by_cached_key(|w| {
                    fleetd_infra::time::UtcTimestamp::parse_rfc3339(&w.ts)
                        .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(&w.ts))
                        .map_or(0i64, |t| (t.as_unix_f64() * 1000.0) as i64)
                });
            }
        }
    }
    let all_rows: Vec<Value> = unique.iter().map(OwnerWord::to_json).collect();
    newest_first(&all_rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn a_relaunch_first_turn_is_no_owner_word_in_the_carry() {
        let dir = std::env::temp_dir().join(format!("pc-owners-recipe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let reader = OwnerReader::new(&dir);
        let (_, template) = fleetd_seats::duty::FIRST_TURN_LINES[0];
        let recipe: String = template.replace("{purpose}", "").split_whitespace().collect::<Vec<_>>().join(" ");
        let line = |text: &str| json!({"type": "user", "isSidechain": false, "sessionId": "s", "promptId": "p", "uuid": "u",
            "timestamp": "2026-12-12T02:27:24.649Z", "origin": {"kind": "human"}, "promptSource": "typed", "turnOrigin": "human",
            "message": {"role": "user", "content": text}}).to_string();
        assert_eq!(reader.word(&line(&recipe)), None, "fleet's recipe is no owner word");
        let his = reader.word(&line("never restart a seat by hand, use the relaunch")).expect("his words are");
        assert!(his.is_correction);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_utf8_line_is_never_served_as_owner_words() {
        let dir = std::env::temp_dir().join(format!("g5-owners-utf8-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let reader = OwnerReader::new(&dir);
        let prefix = r#"{"type":"user","isSidechain":false,"sessionId":"s","promptId":"p","uuid":"u","timestamp":"2026-12-12T02:27:24.649Z","origin":{"kind":"human"},"promptSource":"typed","turnOrigin":"human","message":{"role":"user","content":"keep the heron "#;
        let suffix = r#" ledger whole"}}"#;
        let mut corrupt = prefix.as_bytes().to_vec();
        corrupt.extend_from_slice(&[0xff, 0xfe]);
        corrupt.extend_from_slice(suffix.as_bytes());
        corrupt.push(b'\n');
        let mut good = prefix.as_bytes().to_vec();
        good.extend_from_slice(b"is well");
        good.extend_from_slice(suffix.as_bytes());
        good.push(b'\n');
        let mut both = corrupt.clone();
        both.extend_from_slice(&good);
        let (found, _) = rows_from(&mut std::io::Cursor::new(both), &reader, None, Vec::new());
        assert!(
            found.iter().all(|w| !w.text.contains('\u{FFFD}')),
            "a corrupt UTF-8 line must never be served as the owner's words: {found:?}"
        );
        assert_eq!(found.len(), 1, "the one valid line is still read: {found:?}");
        assert!(found[0].text.contains("keep the heron is well ledger whole"), "{found:?}");
        let (only_bad, _) = rows_from(&mut std::io::Cursor::new(corrupt), &reader, None, Vec::new());
        assert!(only_bad.is_empty(), "a file of one corrupt line yields no owner word: {only_bad:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_reader_caches_settled_resumeturn_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!(
            "g5-owners-resumeturn-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let path = state.join("resumeturn.json");

        let mut root = Map::new();
        for i in 0..120usize {
            let text = format!("resume-injection-{i:04}-{}", "z".repeat(1800));
            let digest = sha256_hex(text.as_bytes());
            let mut history = Map::new();
            history.insert(
                format!("gen-{i}"),
                json!({"generation": format!("gen-{i}"), "text": text, "digest": digest}),
            );
            root.insert(format!("seat-{i:03}"), json!({"typed_injections": history}));
        }
        let target_text = format!("resume-injection-0005-{}", "z".repeat(1800));
        std::fs::write(&path, serde_json::to_vec(&Value::Object(root.clone())).unwrap()).unwrap();
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        // Cold call parses resumeturn.json.
        let cold = OwnerReader::new(&dir);
        assert_eq!(cold.fleet_typed(&target_text), Some(true));
        assert_eq!(cold.fleet_typed("genuine owner prompt"), Some(false));

        // 10 warm calls must NOT re-read 300 KiB resumeturn.json.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let r = OwnerReader::new(&dir);
            assert_eq!(r.fleet_typed(&target_text), Some(true));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 4096,
            "10 warm OwnerReader::new() calls read {warm_rchar}B (expected < 4 KiB; uncached resumeturn.json)"
        );

        // Atomic replacement of resumeturn.json must invalidate immediately.
        drop(clk);
        let new_text = "brand-new-fleet-injection-payload";
        let new_digest = sha256_hex(new_text.as_bytes());
        root.insert(
            "seat-new".into(),
            json!({"typed_injections": {"gen-new": {"generation": "gen-new", "text": new_text, "digest": new_digest}}}),
        );
        fleetd_infra::fs::replace_atomic(
            &path,
            &serde_json::to_vec(&Value::Object(root)).unwrap(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .unwrap();
        let refreshed = OwnerReader::new(&dir);
        assert_eq!(refreshed.fleet_typed(new_text), Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn unread_and_capture_do_not_hang_on_fifo() {
        let dir = std::env::temp_dir().join(format!("g5-owners-w4-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("transcript.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let meta = fs::metadata(&fifo).unwrap();
        let (ino, dev) = (meta.ino(), meta.dev());
        let fifo_str = fifo.to_string_lossy().into_owned();

        let (tx1, rx1) = mpsc::channel();
        let (d1, p1) = (dir.clone(), fifo_str.clone());
        let h1 = std::thread::spawn(move || {
            let _ = unread(&d1, "s-fifo", &p1, &meta);
            let _ = tx1.send(());
        });
        if rx1.recv_timeout(Duration::from_secs(2)).is_err() {
            let _unblock = fs::OpenOptions::new().write(true).open(&fifo);
            let _ = h1.join();
            let _ = fs::remove_dir_all(&dir);
            panic!("owners::unread blocked on a FIFO");
        }
        h1.join().unwrap();

        let (tx2, rx2) = mpsc::channel();
        let (d2, p2) = (dir.clone(), fifo_str);
        let h2 = std::thread::spawn(move || {
            let reader = OwnerReader::new(&d2);
            let snap = capture(&d2, &p2, Some((0, ino, dev)), "s-fifo", &reader);
            let _ = tx2.send(snap.cursor.is_none());
        });
        match rx2.recv_timeout(Duration::from_secs(2)) {
            Ok(empty) => {
                h2.join().unwrap();
                let _ = fs::remove_dir_all(&dir);
                assert!(empty, "capture on FIFO must produce no cursor");
            }
            Err(_) => {
                let _unblock = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = h2.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("owners::capture blocked on a FIFO");
            }
        }
    }

    #[test]
    fn capture_refuses_unbounded_anchor_allocation_on_huge_partial_line() {
        let dir = std::env::temp_dir().join(format!("g5-owners-w4-anchor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transcript.jsonl");
        let mut bytes = json!({ "ok": true }).to_string().into_bytes();
        bytes.push(b'\n');
        bytes.extend(std::iter::repeat_n(b'a', 2 * 1024 * 1024));
        fs::write(&file, &bytes).unwrap();
        let meta = fs::metadata(&file).unwrap();
        let reader = OwnerReader::new(&dir);
        let snap = capture(
            &dir,
            &file.to_string_lossy(),
            Some((meta.len(), meta.ino(), meta.dev())),
            "s-huge-partial",
            &reader,
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(
            snap.cursor.is_none(),
            "capture must refuse binding an unbounded anchor past MAX_ANCHOR_BYTES"
        );
    }

    #[test]
    fn g2_owners_resume_and_cached_zero_reread_on_warm_owners_json() {
        let dir = std::env::temp_dir().join(format!("g5-g2-pc-owners-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state/powercompact")).unwrap();
        let tp = dir.join("transcript.jsonl");
        let tp_str = tp.to_string_lossy().into_owned();
        let line = json!({"type": "user", "text": "probe anchor line"}).to_string() + "\n";
        fs::write(&tp, line.repeat(20)).unwrap();
        let meta = fs::metadata(&tp).unwrap();
        let mut fh = File::open(&tp).unwrap();
        let session = "sess-g2-owners";
        let cache_file = owners_path(&dir, session);
        let pad = "owner words content ".repeat(20);
        let rows: Vec<Value> = (0..1800)
            .map(|i| {
                json!({
                    "id": format!("ow-{i:04}"),
                    "ts": "2026-12-14T00:00:00Z",
                    "text": format!("{pad} {i}"),
                    "family": "claude",
                    "is_correction": false
                })
            })
            .collect();
        save(&cache_file, &tp_str, &meta, session, meta.len(), &mut fh, &rows);
        let cache_len = fs::metadata(&cache_file).unwrap().len();
        assert!(cache_len > 700_000, "owners.json fixture should be >700 KiB, got {cache_len}");

        // Warm cached() and resume().
        assert_eq!(cached(&dir, session).len(), 1800);
        assert_eq!(resume(&cache_file, &tp_str, &meta, &mut fh).map(|(o, r)| (o, r.len())), Some((meta.len(), 1800)));

        // At rest: 5 repeat cached() calls must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(cached(&dir, session).len(), 1800);
        }
        let cached_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(cached_rchar < 1024, "at-rest owners::cached must read 0 file bytes, got {cached_rchar}");

        // At rest: 5 repeat resume() calls must read only the 512 B transcript probe, never the 700+ KiB owners.json.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let (off, got) = resume(&cache_file, &tp_str, &meta, &mut fh).expect("warm resume");
            assert_eq!(off, meta.len());
            assert_eq!(got.len(), 1800);
        }
        let resume_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            resume_rchar < 16 << 10,
            "5 warm owners::resume calls must read < 16 KiB (not 5 * {cache_len} B), got {resume_rchar}"
        );

        // External modification to owners.json must be picked up immediately.
        let small_rows = vec![json!({"id": "ow-new", "ts": "2026-12-14T00:05:00Z", "text": "fresh", "family": "claude", "is_correction": false})];
        let tmp = dir.join(".state/powercompact/replace.tmp");
        let digest = probe(&mut fh, meta.len()).unwrap();
        let doc = json!({"v": OWNERS_V, "path": tp_str, "dev": meta.dev(), "ino": meta.ino(), "family": "claude", "sid": session, "offset": meta.len(), "probe": digest, "rows": small_rows});
        fs::write(&tmp, doc.to_string() + "\n").unwrap();
        fs::rename(&tmp, &cache_file).unwrap();
        assert_eq!(cached(&dir, session).len(), 1);
        assert_eq!(cached(&dir, session)[0].id, "ow-new");

        // Symlink at owners.json must fail closed.
        let target = dir.join(".state/powercompact/real-owners.json");
        fs::rename(&cache_file, &target).unwrap();
        std::os::unix::fs::symlink(&target, &cache_file).unwrap();
        assert!(cached(&dir, session).is_empty());
        assert!(resume(&cache_file, &tp_str, &meta, &mut fh).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g2_owners_capture_reuses_ahead_cache_without_rescanning_from_zero() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-g2-pc-cap-ahead-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state/powercompact")).unwrap();
        let tp = dir.join("sess-ahead.jsonl");
        let tp_str = tp.to_string_lossy().into_owned();
        let session = "sess-ahead";
        let owner_row = json!({
            "type": "user",
            "sessionId": session,
            "promptId": "p-1",
            "timestamp": "2026-12-14T00:00:00Z",
            "turnOrigin": "human",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "message": {"role": "user", "content": "keep this exact owner instruction"}
        });
        let pad = "a".repeat(1000);
        {
            let mut f = fs::File::create(&tp).unwrap();
            writeln!(f, "{owner_row}").unwrap();
            for i in 0..2000 {
                writeln!(f, "{}", json!({"type": "assistant", "seq": i, "pad": pad})).unwrap();
            }
        }
        let cut = fs::metadata(&tp).unwrap().len();
        assert!(cut > 2_000_000, "fixture should be >2 MiB, got {cut}");

        // Simulate fallback::after_prompt advancing the transcript & .owners.json past PreCompact's cut
        // with non-owner assistant/progress records before settle_precompact runs owners::capture at `cut`.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&tp).unwrap();
            for i in 0..10 {
                writeln!(f, "{}", json!({"type": "progress", "n": i, "msg": "post-cut progress"})).unwrap();
            }
        }
        let meta = fs::metadata(&tp).unwrap();
        let reader = OwnerReader::new(&dir);
        // Warm .owners.json to meta.len() (> cut).
        let full_snap = capture(&dir, &tp_str, Some((meta.len(), meta.ino(), meta.dev())), session, &reader);
        assert_eq!(full_snap.words.len(), 1);

        // Now call capture() at the earlier PreCompact `cut` (< saved_offset):
        // must verify the small [cut..saved_offset] tail has 0 owner words and reuse saved rows
        // instead of rescanning the full 2 MiB transcript from byte 0!
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let cut_snap = capture(&dir, &tp_str, Some((cut, meta.ino(), meta.dev())), session, &reader);
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(cut_snap.cursor.is_some(), "cut snapshot must still bind a valid cursor");
        assert_eq!(cut_snap.words.len(), 1);
        assert_eq!(cut_snap.words[0].text, "keep this exact owner instruction");
        assert!(
            delta < 64 << 10,
            "owners::capture at cut < saved_offset must read < 64 KiB (not rescan full {cut} B from byte 0), got {delta} B"
        );

        // Control: when a real owner word DID arrive in [cut..saved_offset], capture(cut) must NOT include it!
        {
            let mut f = fs::OpenOptions::new().append(true).open(&tp).unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "sessionId": session,
                    "promptId": "p-2",
                    "timestamp": "2026-12-14T00:05:00Z",
                    "turnOrigin": "human",
                    "origin": {"kind": "human"},
                    "promptSource": "typed",
                    "message": {"role": "user", "content": "post-cut owner word"}
                })
            )
            .unwrap();
        }
        let meta2 = fs::metadata(&tp).unwrap();
        let full2 = capture(&dir, &tp_str, Some((meta2.len(), meta2.ino(), meta2.dev())), session, &reader);
        assert_eq!(full2.words.len(), 2);
        let cut_snap2 = capture(&dir, &tp_str, Some((cut, meta2.ino(), meta2.dev())), session, &reader);
        assert_eq!(cut_snap2.words.len(), 1, "post-cut owner word must not leak into earlier cut");
        assert_eq!(cut_snap2.words[0].text, "keep this exact owner instruction");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_user_explicit_records_apply_provenance_and_incremental_owners_cache() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-owners-agy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state/powercompact")).unwrap();
        let reader = OwnerReader::new(&dir);

        let agy_line = |step: i64, source: &str, ts: &str, body: &str| {
            json!({
                "step_index": step,
                "source": source,
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": ts,
                "content": format!("<USER_REQUEST>\n{body}\n</USER_REQUEST>"),
            })
            .to_string()
        };

        assert_eq!(
            reader.word(&agy_line(0, "USER_EXPLICIT", "2026-12-15T03:45:23Z", "Fresh conversation on release 018b4e9e66 after a planned move")),
            None
        );
        assert_eq!(
            reader.word(&agy_line(
                1,
                "USER_EXPLICIT",
                "2026-12-15T07:44:55Z",
                "Back after a restart of your process. Run `fleet seat boot-brief --rearm` (it re-arms your inbox beacon), then `fleet chat read`."
            )),
            None
        );
        assert_eq!(
            reader.word(&agy_line(2, "USER_EXPLICIT", "2026-12-16T23:27:20Z", "[from beacons] no live beacon reaches you")),
            None
        );
        assert_eq!(
            reader.word(&agy_line(3, "USER_EXPLICIT", "2026-12-18T22:56:13Z", "[from seat-events] start your open assignment")),
            None
        );
        assert_eq!(
            reader.word(&agy_line(4, "SYSTEM", "2026-12-19T19:00:00Z", "Never drop the carry after compaction")),
            None
        );

        let real = reader
            .word(&agy_line(6937, "USER_EXPLICIT", "2026-12-15T22:14:14Z", "Never drop the carry after compaction"))
            .expect("genuine AGY USER_EXPLICIT prompt qualifies");
        assert_eq!(real.id, "step-6937");
        assert_eq!(real.ts, "2026-12-15T22:14:14Z");
        assert_eq!(real.text, "Never drop the carry after compaction");
        assert_eq!(real.family, "agy");
        assert!(real.is_correction);

        let tp = dir.join("agy-transcript.jsonl");
        let tp_str = tp.to_string_lossy().into_owned();
        {
            let mut f = fs::File::create(&tp).unwrap();
            writeln!(f, "{}", agy_line(6937, "USER_EXPLICIT", "2026-12-15T22:14:14Z", "Never drop the carry after compaction")).unwrap();
        }
        let m1 = fs::metadata(&tp).unwrap();
        let s1 = capture(&dir, &tp_str, Some((m1.len(), m1.ino(), m1.dev())), "agy-sess", &reader);
        assert_eq!(s1.words.len(), 1);
        assert_eq!(s1.words[0].family, "agy");

        {
            let mut f = fs::OpenOptions::new().append(true).open(&tp).unwrap();
            writeln!(f, "{}", agy_line(7000, "USER_EXPLICIT", "2026-12-15T23:00:00Z", "Keep the incremental cache warm")).unwrap();
        }
        let m2 = fs::metadata(&tp).unwrap();
        let s2 = capture(&dir, &tp_str, Some((m2.len(), m2.ino(), m2.dev())), "agy-sess", &reader);
        assert_eq!(s2.words.len(), 2);
        assert_eq!(s2.words[0].id, "step-7000");
        assert_eq!(s2.words[1].id, "step-6937");

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: Devin PreCompact storms re-read multi-MiB ATIF JSON transcripts on every call when uncached,
    /// stalling hook settlement; parsed user steps must cache by FileStamp and invalidate immediately on rewrite.
    #[test]
    fn capture_devin_caches_unchanged_atif_transcript_and_invalidates_on_rewrite() {
        let dir = std::env::temp_dir().join(format!("g5-owners-devin-atif-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        fs::write(dir.join(".state/resumeturn.json"), "{}").unwrap();
        let tx_dir = dir.join("devin/cli/transcripts");
        fs::create_dir_all(&tx_dir).unwrap();
        let atif = tx_dir.join("devin-sess.json");

        let make_atif = |msgs: &[(&str, &str)]| -> Vec<u8> {
            let mut steps = Vec::with_capacity(msgs.len() + 260);
            for (i, (ts, msg)) in msgs.iter().enumerate() {
                steps.push(json!({"step_id": i + 1, "source": "user", "timestamp": ts, "message": msg, "extra": {"telemetry": {"source": "user"}}}));
            }
            let bulk = "a".repeat(4096);
            for i in 0..260usize {
                steps.push(json!({"step_id": 100 + i, "source": "agent", "timestamp": "2026-12-26T08:00:00Z", "message": bulk}));
            }
            serde_json::to_vec(&json!({"schema_version": "ATIF-v1.7", "steps": steps})).unwrap()
        };

        let raw1 = make_atif(&[("2026-12-26T08:00:01Z", "Keep the read rate under 2 MB/s")]);
        assert!(raw1.len() > 1_000_000);
        fs::write(&atif, &raw1).unwrap();
        let atif_str = atif.to_string_lossy().into_owned();
        let reader = OwnerReader::new(&dir);

        let cold = capture_devin(&dir, Some(&atif_str), None, None, "devin-sess", 0, 1_798_272_010.0, &reader);
        assert_eq!(cold.len(), 1);

        // 8 repeat calls inside the 2 s racy window must not re-read the >1 MiB ATIF JSON.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..8 {
            assert_eq!(capture_devin(&dir, Some(&atif_str), None, None, "devin-sess", 0, 1_798_272_012.0, &reader).len(), 1);
        }
        let racy_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(racy_rchar < 64 * 1024, "8 racy capture_devin calls read {racy_rchar} B (expected < 64 KiB)");

        // Atomic rewrite inside the 2 s window must invalidate immediately.
        let raw2 = make_atif(&[
            ("2026-12-26T08:00:01Z", "Keep the read rate under 2 MB/s"),
            ("2026-12-26T08:01:00Z", "Never skip the verification step"),
        ]);
        fleetd_infra::fs::replace_atomic(&atif, &raw2, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).unwrap();
        let updated = capture_devin(&dir, Some(&atif_str), None, None, "devin-sess", 0, 1_798_272_065.0, &reader);
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].text, "Never skip the verification step");

        // Settled repeat calls (>2 s old) must read < 16 KiB.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(capture_devin(&dir, Some(&atif_str), None, None, "devin-sess", 0, 1_798_272_070.0, &reader).len(), 2);
        }
        let settled_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(settled_rchar < 16 * 1024, "5 settled capture_devin calls read {settled_rchar} B (expected < 16 KiB)");
        let _ = fs::remove_dir_all(&dir);
    }
}
