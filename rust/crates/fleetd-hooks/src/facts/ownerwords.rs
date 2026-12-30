
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const IDLE_TTL: Duration = fleetd_infra::filecache::DEFAULT_IDLE_TTL;

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::regex::{python as py_regex, Regex};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::{catalog_default, is_py_space, LiveFactContext, LiveReader};
use crate::settle::owner_provenance::{opens_a_machine_envelope, paste_inner, poster_mark, upkeep_prompt, Ledgers};
use fleetd_chat::askedbefore::Whose;

pub(crate) static READERS: &[(&str, LiveReader)] = &[("ownerwords.find", read_find), ("ownerwords.nearest", read_nearest), ("ownerwords.asked", read_asked), ("ownerwords.names", read_names)];

/// Excerpt width around a matched owner-words hit (formerly `quote_check.context_chars`).
const QUOTE_CONTEXT_CHARS: usize = 300;
/// Maximum MiB read from the active transcript tail on a record miss (formerly `quote_check.miss_scan_mb`).
const QUOTE_MISS_SCAN_MB: i64 = 8;
/// Phrases attributing speech to the owner (formerly `quote_check.subject_words`).
const QUOTE_SUBJECT_WORDS: &[&str] = &[
    "owner", "per the owner", "his ruling", "his rule", "his word", "his words", "his correction",
    "his line", "his cap", "his limit", "his call", "his order", "his ask", "his decision",
    "his veto", "his goal", "his request", "he said", "he says", "he set", "he ruled", "he wants",
    "he asked", "he told", "he decided", "he repeated", "he wrote", "he approved", "your ruling",
    "your correction", "you ruled", "you said",
];
/// Record paths one process holds an index for (tests open many estates).
const HELD_MAX: usize = 16;
const HUMAN: &[u8] = b"\"turnOrigin\":\"human\"";
const QUEUED: &[u8] = b"\"queued_command\"";

/// `ownerwords.asked`: the note for an act that hands the owner a question, from the one lookup `fleet asks add` makes too
/// (fleetd_chat::askedbefore), or null. It never fails: a lookup that is late or cannot read says so in the note, and the act goes.
fn read_asked(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let word = |n: usize| args.get(n).and_then(Value::as_str).unwrap_or("");
    let asker = fleetd_chat::askedbefore::Asker {
        global: ctx.global_dir.clone(),
        seats: ctx.front_state_root().to_path_buf(),
        seat: super::seat::resolved_seat(ctx),
        limit: None,
    };
    let most = ctx.deadline.map(|end| {
        let left = end.saturating_duration_since(std::time::Instant::now()).as_secs_f64() * 1000.0;
        fleetd_infra::time::safe_duration_secs((left - super::state_claim::call_deadline_headroom_ms(left, &ctx.settings)).max(0.0) / 1000.0)
    });
    Ok(fleetd_chat::askedbefore::note(&asker, word(0), word(1), most).map_or(Value::Null, |(key, text)| json!({"key": key, "text": text})))
}

/// `ownerwords.names`: the names he goes by, so the rule knows a quote given to him by name.
fn read_names(ctx: &LiveFactContext, _args: &Value) -> Result<Value, String> {
    Ok(json!(setting_words(ctx, "chat.owner_names").iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect::<Vec<_>>()))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'%'
}

fn find_words(lowered: &str) -> Vec<&str> {
    let b = lowered.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if !is_word_byte(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_word_byte(b[i]) {
            i += 1;
        }
        while i + 1 < b.len() && (b[i] == b'\'' || b[i] == b'-') && is_word_byte(b[i + 1]) {
            i += 1;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
        }
        out.push(&lowered[start..i]);
    }
    out
}

pub(crate) fn content_words(lowered: &str) -> BTreeSet<String> {
    find_words(lowered)
        .into_iter()
        .filter(|w| !STOP.contains(w) && (w.len() > 2 || w.bytes().any(|c| c.is_ascii_digit())))
        .map(str::to_string)
        .collect()
}

fn words(text: &str) -> BTreeSet<String> {
    content_words(&fold(text).to_lowercase())
}

pub(crate) use fleetd_infra::ownerwords::{fold, fold_char, withdrawn_path};
use crate::secondtime::Message;
use fleetd_infra::ownerwords::{STOP, excerpt, lower_in_place, strip_pasted, word_hash, Span, WordIndex};

fn cite(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!(
        "reopen: row {short} of the owner's record (quote_check.record_file, default <fleet global>/.state/owner-words.jsonl: \
         his words verbatim and the transcript place they came from); a directive's row closes with fleet chat ack {short} done \
         --sha S|--task T|--reply TEXT"
    )
}

fn when(at: &str) -> String {
    let at = if at.is_empty() { "date unknown" } else { at };
    at.chars().take(16).map(|c| if c == 'T' { ' ' } else { c }).collect()
}

fn lines(data: &[u8], end: usize) -> impl Iterator<Item = (usize, &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let nl = data[at..end].iter().position(|b| *b == b'\n').map_or(end, |p| at + p);
        let line = (at, &data[at..nl]);
        at = nl + 1;
        Some(line)
    })
}

/// `len` bytes of `file` from `offset`.
fn read_at(file: &mut File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut data)?;
    Ok(data)
}

/// What the record's row holds besides what is read as his.
struct Kept {
    /// The row's whole text where a program's part is left out of his words.
    entire: Option<Box<str>>,
    /// The transcript and the byte in it the row was read at.
    place: Option<(Box<str>, u64)>,
}


fn is_already_flat(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return true;
    }
    if !s.is_ascii() || b[0] == b' ' || b[b.len() - 1] == b' ' {
        return false;
    }
    let mut prev_space = false;
    for &c in b {
        if c == b' ' {
            if prev_space {
                return false;
            }
            prev_space = true;
        } else if c.is_ascii_control() {
            return false;
        } else {
            prev_space = false;
        }
    }
    true
}

fn contains_ascii_ci(hay: &[u8], needle: &[u8]) -> bool {
    let n = needle.len();
    if n == 0 {
        return true;
    }
    if n > hay.len() {
        return false;
    }
    let first = needle[0];
    let last = hay.len() - n;
    let mut i = 0;
    while i <= last {
        if hay[i].to_ascii_lowercase() == first && hay[i..i + n].eq_ignore_ascii_case(needle) {
            return true;
        }
        i += 1;
    }
    false
}

fn longest_ascii_alnum(piece: &str) -> Option<&[u8]> {
    let b = piece.as_bytes();
    let (mut best, mut i) = (&b[0..0], 0usize);
    while i < b.len() {
        if !(b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        if i - start > best.len() {
            best = &b[start..i];
        }
    }
    (!best.is_empty()).then_some(best)
}

/// Where a held row stands. A row read off a live transcript is not in the record: what asks for the record leaves it out.
#[derive(Clone, Copy, PartialEq)]
enum Stands {
    Record,
    Transcript,
    /// The record gave the row since, further on.
    Replaced,
}

/// Sorted unique interned content-word IDs for one row (4 bytes/word instead of a per-row `BTreeSet<String>`).
struct SeenIds(Box<[u32]>);

impl SeenIds {
    fn contains(&self, id: u32) -> bool {
        self.0.binary_search(&id).is_ok()
    }

    fn iter(&self) -> std::slice::Iter<'_, u32> {
        self.0.iter()
    }
}


/// Process-local content-word interner for one `Index`, keyed by 64-bit word hash (zero key string heap).
#[derive(Default)]
struct WordVocab {
    ids: HashMap<u64, u32>,
}

impl WordVocab {
    fn intern(&mut self, word: &str) -> u32 {
        let h = word_hash(word);
        if let Some(&id) = self.ids.get(&h) {
            return id;
        }
        let id = u32::try_from(self.ids.len()).unwrap_or(u32::MAX);
        self.ids.insert(h, id);
        id
    }

    fn get(&self, word: &str) -> Option<u32> {
        self.ids.get(&word_hash(word)).copied()
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    fn shrink_to_fit(&mut self) {
        self.ids.shrink_to_fit();
    }
}


/// A row's seat, its session and the message.
pub(crate) type HisRow = (Option<String>, Option<String>, Message);

pub(crate) struct Row {
    stands: Stands,
    pub(crate) id: Box<str>,
    pub(crate) at: Box<str>,
    /// `at` in seconds.
    pub(crate) epoch: Option<f64>,
    seat: Option<Box<str>>,
    session: Option<Box<str>>,
    /// The seat he sent it to from his console (`fleetd_infra::ownerwords::sent_to`).
    to: Option<Box<str>>,
    /// The seat he said it to by phone (`fleetd_infra::ownerwords::phoned_to`): heard there, typed by nobody.
    phoned: Option<Box<str>>,
    /// Who typed it, as the record names them.
    speakers: Box<[String]>,
    /// The one kept text copy (attributed text when proven, else whole text); `flat()`, `body()`, `low()`, and
    /// `own()` derive from this on demand instead of holding 4-5 redundant copies per row.
    text: Box<str>,
    /// The interned content words of `own`, sorted unique, which the nearest record is looked for by.
    seen: SeenIds,
    /// The same of the whole row, pasted text and a program's part included; `None` matches `seen`.
    every_word: Option<SeenIds>,
    kept: Option<Box<Kept>>,
    /// Another speaker's name stands on it (`speaker_by` "tag").
    tagged: bool,
    /// The record's byte just past the row (0: not in the record).
    end: u64,
    /// Said to a seat or in a session, and neither blank, nor another's private message, nor a machine's text.
    pub(crate) heard: bool,
    /// A heard row whose words correct something (`powercompact::owners::is_correction`).
    pub(crate) corrects: bool,
    /// A DM he typed in the console (fleetd_infra::ownerwords::private): the seat that has it may quote it, no other is shown it.
    private: bool,
    /// He typed it in his console (`speaker_by`), which is no pane.
    console: bool,
    /// A trusted source gives the words to a person (`fleetd_infra::ownerwords::attributed`); without one they are no order.
    proven: bool,
}

impl Row {
    /// What `Whose::doubt` judges. An agent's text is put into a pane, never into his console: there, what he wrote is
    /// his even where it holds his own name or a seat's opening words.
    fn judged(&self) -> Option<String> {
        self.own().map(|own| if self.console { String::new() } else { own })
    }

    /// A trusted source gives the words to him, or a program's list holds them.
    fn typed_by_him(&self) -> bool {
        self.proven || self.id.starts_with(fleetd_infra::ownerwords::LISTED_ID)
    }

    /// His words as he typed them, or as they were heard by phone.
    pub(crate) fn words(&self) -> Option<&str> {
        (self.typed_by_him() || self.by_phone()).then(|| self.typed())
    }

    /// He said it by phone: context for whoever reads it, and nobody's typed word.
    pub(crate) fn by_phone(&self) -> bool {
        self.phoned.is_some()
    }

    fn typed(&self) -> &str {
        &self.text
    }

    /// The seat the words were said at: the one he sent them to or spoke to by phone, else the one the row names.
    pub(crate) fn said_at(&self) -> Option<&str> {
        self.to.as_deref().or(self.phoned.as_deref()).or(self.seat.as_deref())
    }

    pub(crate) fn session(&self) -> &str {
        self.session.as_deref().unwrap_or("")
    }

    /// `width` characters of his words around `at`, or that they are private.
    fn shown(&self, at: usize, width: usize) -> String {
        if self.private { "(a private message, not shown)".to_string() } else { excerpt(&self.body(), at, width) }
    }

    fn flat(&self) -> Cow<'_, str> {
        if is_already_flat(&self.text) { Cow::Borrowed(&self.text) } else { Cow::Owned(fold(&self.text)) }
    }

    fn body(&self) -> Cow<'_, str> {
        if self.text.contains("<pasted_content") { Cow::Owned(fold(&strip_pasted(&self.text))) } else { self.flat() }
    }

    fn low(&self) -> Cow<'_, str> {
        let body = self.body();
        if body.is_ascii() && !body.bytes().any(|b| b.is_ascii_uppercase()) {
            body
        } else {
            Cow::Owned(lower_in_place(&body))
        }
    }

    fn own(&self) -> Option<String> {
        fleetd_chat::askedbefore::his_own(&self.text)
    }

    fn clear_replaced(&mut self) {
        self.stands = Stands::Replaced;
        self.text = "".into();
        self.seen = SeenIds(Box::new([]));
        self.every_word = None;
        self.kept = None;
        self.speakers = Box::new([]);
        self.seat = None;
        self.session = None;
        self.to = None;
        self.phoned = None;
    }
}

struct Withdrawals {
    path: PathBuf,
    ino: Option<(u64, u64)>,
    offset: u64,
    ids: HashSet<String>,
    version: u64,
    why: Option<String>,
    corrupt: bool,
}

impl Withdrawals {
    fn new(path: PathBuf) -> Self {
        Withdrawals { path, ino: None, offset: 0, ids: HashSet::new(), version: 0, why: None, corrupt: false }
    }

    fn restart(&mut self) {
        let version = self.version + 1;
        *self = Withdrawals::new(std::mem::take(&mut self.path));
        self.version = version;
    }

    fn refresh(&mut self) {
        let mut file = match open_no_follow(&self.path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if self.offset > 0 || self.ino.is_some() {
                    self.restart(); // the sidecar was taken away: every row it withdrew stands again
                }
                self.why = None;
                return;
            }
            Err(e) => {
                self.why = Some(format!("the withdrawal record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                return;
            }
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(e) => {
                self.why = Some(format!("the withdrawal record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                return;
            }
        };
        if self.ino != Some((meta.dev(), meta.ino())) || meta.len() < self.offset {
            self.restart();
            self.ino = Some((meta.dev(), meta.ino()));
        }
        if meta.len() > self.offset {
            let data = match read_at(&mut file, self.offset, meta.len() - self.offset) {
                Ok(d) => d,
                Err(e) => {
                    self.why = Some(format!("the withdrawal record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                    return;
                }
            };
            let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
            for (_, raw) in lines(&data, end).filter(|(_, l)| !l.is_empty()) {
                let line = serde_json::from_slice::<Value>(raw).ok();
                let id = line.as_ref().and_then(|l| l.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty());
                match (id, line.as_ref().and_then(|l| l.get("act")).and_then(Value::as_str)) {
                    (Some(id), Some("withdraw")) => {
                        self.ids.insert(id.to_string());
                    }
                    (Some(id), Some("restore")) => {
                        self.ids.remove(id);
                    }
                    _ => self.corrupt = true,
                }
            }
            if end > 0 {
                self.version += 1;
            }
            self.offset += end as u64;
        }
        self.why = self.corrupt.then(|| "corrupt withdrawal record".to_string());
    }
}

/// A transcript's read position: its (dev, inode), the offset read up to, and whether a line in it did not parse.
type Active = ((u64, u64), u64, bool);

pub(crate) struct Index {
    path: PathBuf,
    stamp: Option<FileStamp>,
    offset: u64,
    head: Vec<u8>,
    every: Vec<Row>,
    /// `every` less the withdrawn rows, by position: the rows a lookup reads.
    rows: Vec<usize>,
    /// Which of `every` hold a word, by position.
    held: WordIndex,
    /// Each id's row, by position in `every`.
    ids: HashMap<Box<str>, usize>,
    /// The id in a last line the record has not ended yet.
    torn: Option<String>,
    vocab: WordVocab,
    /// Document frequency per interned word id (`df[word_id as usize]`).
    df: Vec<u32>,
    why: Option<String>,
    /// Why the last read of the record gave nothing.
    unread: Option<(ErrorKind, String)>,
    /// What was held when the record went away: what he said does not change with it.
    before: Option<Box<Index>>,
    corrupt: bool,
    active: HashMap<PathBuf, Active>,
    gone: Withdrawals,
    gone_seen: Option<u64>,
    /// Both files have been read at least once.
    whole: bool,
}

impl Index {
    fn new(path: PathBuf) -> Self {
        let gone = Withdrawals::new(withdrawn_path(&path));
        Index {
            path,
            stamp: None,
            offset: 0,
            head: Vec::new(),
            every: Vec::new(),
            rows: Vec::new(),
            held: WordIndex::default(),
            ids: HashMap::new(),
            torn: None,
            vocab: WordVocab::default(),
            df: Vec::new(),
            why: None,
            unread: None,
            before: None,
            corrupt: false,
            active: HashMap::new(),
            gone,
            gone_seen: None,
            whole: false,
        }
    }

    fn bump_df(&mut self, word_id: u32) {
        let idx = word_id as usize;
        if idx >= self.df.len() {
            self.df.resize(idx + 1, 0);
        }
        self.df[idx] = self.df[idx].saturating_add(1);
    }

    fn restart(&mut self) {
        *self = Index::new(std::mem::take(&mut self.path));
    }

    pub(crate) fn refresh(&mut self, settings: &BTreeMap<String, Value>) {
        self.read(settings);
        self.withdraw();
    }

    /// The rows the record holds that stand, oldest first.
    pub(crate) fn recorded(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().map(|n| &self.every[*n]).filter(|r| r.stands == Stands::Record)
    }

    /// [`Self::recorded`] with the withdrawn ones: they name their session's seat too.
    pub(crate) fn every_recorded(&self) -> impl Iterator<Item = &Row> {
        self.every.iter().filter(|r| r.stands == Stands::Record)
    }

    /// The index to answer the words of earlier sessions from, and why it does not read when none can: a record that is
    /// away or unreadable leaves what was read of it before. `had`: words were found in it before, so its absence is a loss.
    pub(crate) fn earlier(&self, had: bool) -> Result<&Index, String> {
        let why = match &self.unread {
            None => self.gone.why.clone(),
            Some((ErrorKind::NotFound, _)) if self.before.is_none() && !had => None,
            Some((_, e)) => Some(format!("the owner-words record {} does not read ({e})", self.path.display())),
        };
        let held = self.before.as_deref().unwrap_or(self);
        why.filter(|_| !held.whole).map_or(Ok(held), Err)
    }

    /// The record did not read, for `io_class` `class` and in the system's own words `e`.
    fn not_read(&mut self, kind: ErrorKind, class: &str, e: String) {
        self.why = Some(format!("the record did not read ({class})"));
        self.unread = Some((kind, e));
    }

    fn withdraw(&mut self) {
        self.gone.refresh();
        if self.gone_seen != Some(self.gone.version) {
            self.gone_seen = Some(self.gone.version);
            self.rows.clear();
            self.df.fill(0);
            if self.df.len() < self.vocab.len() {
                self.df.resize(self.vocab.len(), 0);
            }
            for (n, row) in self.every.iter().enumerate().filter(|(_, r)| r.stands != Stands::Replaced) {
                if !self.gone.ids.contains(row.id.as_ref()) {
                    self.rows.push(n);
                    for &w in row.seen.iter() {
                        let idx = w as usize;
                        if idx < self.df.len() {
                            self.df[idx] = self.df[idx].saturating_add(1);
                        }
                    }
                }
            }
        }
        self.whole |= self.unread.is_none() && self.gone.why.is_none();
        if self.why.is_none() {
            self.why = self.gone.why.clone();
        }
    }

    fn read(&mut self, settings: &BTreeMap<String, Value>) {
        let mut file = match open_no_follow(&self.path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let before = self.before.take().or_else(|| self.stamp.is_some().then(|| Box::new(std::mem::replace(self, Index::new(self.path.clone())))));
                self.restart();
                self.before = before;
                self.not_read(e.kind(), "", e.to_string());
                self.why = Some(format!("no record yet at {}", self.path.display()));
                return;
            }
            Err(e) => return self.not_read(e.kind(), fleetd_infra::unit_census::io_class(&e), e.to_string()),
        };
        let stamp = match file.metadata() {
            Ok(m) if m.is_file() => FileStamp::from_meta(&m),
            Ok(_) => return self.not_read(ErrorKind::Other, "IsADirectoryError", "it is no file".to_string()),
            Err(e) => return self.not_read(e.kind(), fleetd_infra::unit_census::io_class(&e), e.to_string()),
        };
        (self.before, self.unread) = (None, None);
        let held = self.stamp;
        if held.is_none_or(|h| (h.dev, h.ino) != (stamp.dev, stamp.ino) || stamp.len < self.offset || (stamp.len == h.len && stamp != h)) {
            self.restart();
        }
        self.stamp = Some(stamp);
        if stamp.len == self.offset {
            self.torn = None;
            self.why = self.corrupt.then(|| "corrupt owner record".to_string());
            return;
        }
        if !self.head.is_empty() {
            // Replaced under the same inode: read it again whole.
            match read_at(&mut file, 0, self.head.len() as u64) {
                Ok(probe) if probe == self.head => {}
                Ok(_) => {
                    self.restart();
                    self.stamp = Some(stamp);
                }
                Err(e) => return self.not_read(e.kind(), fleetd_infra::unit_census::io_class(&e), e.to_string()),
            }
        }
        let data = match read_at(&mut file, self.offset, stamp.len - self.offset) {
            Ok(d) => d,
            Err(e) => return self.not_read(e.kind(), fleetd_infra::unit_census::io_class(&e), e.to_string()),
        };
        let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1); // a torn tail waits for its newline
        let cold = self.offset == 0;
        if cold {
            self.head = data[..end.min(64)].to_vec();
        }
        for (at, raw) in lines(&data, end).filter(|(_, l)| !l.is_empty()) {
            let n = self.every.len();
            let added = match serde_json::from_slice::<Value>(raw) {
                Ok(Value::Object(row)) => self.add(&row, settings, Stands::Record),
                _ => false,
            };
            self.corrupt |= !added;
            if let Some(row) = self.every.get_mut(n) { row.end = self.offset + (at + raw.len() + 1) as u64; }
        }
        if cold {
            self.every.shrink_to_fit();
            self.rows.shrink_to_fit();
            self.df.shrink_to_fit();
            self.held.shrink_to_fit();
            self.vocab.shrink_to_fit();
            self.ids.shrink_to_fit();
        }
        self.torn = serde_json::from_slice::<Value>(&data[end..]).ok().and_then(|l| l.get("id").and_then(Value::as_str).map(str::to_owned));
        self.offset += end as u64;
        self.why = if self.corrupt {
            Some("corrupt owner record".to_string())
        } else if end < data.len() {
            Some("incomplete owner record".to_string())
        } else {
            None
        };
    }

    fn add(&mut self, row: &Map<String, Value>, settings: &BTreeMap<String, Value>, stands: Stands) -> bool {
        let (Some(id), Some(whole)) = (row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()), row.get("text").and_then(Value::as_str))
        else {
            return false;
        };
        if let Some(&n) = self.ids.get(id) {
            if (self.every[n].stands, stands) != (Stands::Transcript, Stands::Record) {
                return true;
            }
            self.every[n].clear_replaced();
            self.gone_seen = None; // the rows and their word counts are taken again
        }
        self.ids.insert(id.into(), self.every.len());
        let given = fleetd_infra::ownerwords::attributed(row);
        let proven = given.is_ok();
        // Only what he typed of it is read as his; a prompt that is not his is held whole, and named for what it is.
        let text = given.as_deref().unwrap_or(whole);
        let body = if text.contains("<pasted_content") {
            Cow::Owned(fold(&strip_pasted(text)))
        } else if is_already_flat(text) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(fold(text))
        };
        let low_str = lower_in_place(&body);
        self.held.add(self.every.len() as u32, &low_str);
        let own_opt = fleetd_chat::askedbefore::his_own(text);
        let mut seen_of = |text: &str| {
            let mut ids: Vec<u32> = words(text).into_iter().map(|w| self.vocab.intern(&w)).collect();
            ids.sort_unstable();
            ids.dedup();
            SeenIds(ids.into_boxed_slice())
        };
        let seen = seen_of(own_opt.as_deref().unwrap_or(""));
        let every_word = Some(seen_of(whole)).filter(|w| w.0 != seen.0);
        let at: Box<str> = row.get("at").and_then(Value::as_str).unwrap_or("").into();
        let seat: Option<Box<str>> = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(Into::into);
        let session: Option<Box<str>> = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(Into::into);
        if !self.gone.ids.contains(id) {
            self.rows.push(self.every.len());
            for &w in seen.iter() {
                self.bump_df(w);
            }
        }
        let to: Option<Box<str>> = fleetd_infra::ownerwords::sent_to(row).map(Into::into);
        let phoned: Option<Box<str>> = fleetd_infra::ownerwords::phoned_to(row).map(Into::into);
        let private = fleetd_infra::ownerwords::private(row);
        let heard = (to.is_some() || phoned.is_some() || session.is_some() && !private) && !whole.trim().is_empty() && !machine(whole, settings);
        let corrects = heard && phoned.is_none() && crate::powercompact::owners::is_correction(text);
        let speakers = fleetd_chat::askedbefore::speakers(row).into_boxed_slice();
        let place = row.get("place").and_then(|place| Some((place["file"].as_str()?.into(), place["offset"].as_u64()?)));
        let kept = Kept { entire: (text != whole).then(|| whole.into()), place };
        self.every.push(Row {
            stands,
            kept: (kept.entire.is_some() || kept.place.is_some()).then(|| kept.into()),
            tagged: row.get("speaker_by").and_then(Value::as_str) == Some("tag"),
            end: 0,
            id: id.into(),
            epoch: UtcTimestamp::parse_iso_utc(&at).map(UtcTimestamp::as_unix_f64),
            at,
            seat,
            session,
            to,
            phoned,
            speakers,
            text: text.into(),
            seen,
            every_word,
            heard,
            corrects,
            private,
            console: row.get("speaker_by").and_then(Value::as_str) == Some("console"),
            proven,
        });
        true
    }

    fn refresh_miss(
        &mut self,
        transcript: Option<&str>,
        cap: u64,
        settings: &BTreeMap<String, Value>,
        reader: &Ledgers<'_>,
    ) {
        self.refresh(settings);
        let Some(path) = transcript.filter(|t| !t.is_empty()).map(PathBuf::from) else { return };
        let unreadable = |e: &std::io::Error| Some(format!("active transcript unreadable ({})", fleetd_infra::unit_census::io_class(e)));

        struct WarmTailHit {
            tail: crate::transcript_tail::TailRead,
            ino: (u64, u64),
            offset: u64,
            corrupt: bool,
            slice_off: usize,
        }

        // Fast path: regular non-symlink transcript when `transcript_tail` is enabled. Reuses the
        // process-wide bounded tail cache (0 B settled / small overlap probe / incremental delta)
        // instead of re-reading up to `quote_check.miss_scan_mb` (8 MiB) cold on every miss.
        let mut tail_hit: Option<WarmTailHit> = None;
        if crate::transcript_tail::hold_bytes(settings) > 0 {
            if let Ok(smeta) = std::fs::symlink_metadata(&path) {
                if smeta.file_type().is_file() {
                    let sino = (smeta.dev(), smeta.ino());
                    let ssize = smeta.len();
                    let (held, mut off, _) = self.active.get(&path).copied().unwrap_or(((0, 0), 0, false));
                    if held != sino || off > ssize {
                        off = 0;
                    }
                    let want = if ssize - off > cap { cap + 1 } else { ssize - off };
                    if let Ok(tail) = crate::transcript_tail::read_tail(&path, want, settings) {
                        let tino = (tail.dev, tail.ino);
                        let tsize = tail.size;
                        let (theld, mut toff, mut tcorrupt) = self.active.get(&path).copied().unwrap_or(((0, 0), 0, false));
                        if theld != tino || toff > tsize {
                            (toff, tcorrupt) = (0, false);
                        }
                        let capped = tsize - toff > cap;
                        let rstart = if capped { tsize - cap - 1 } else { toff };
                        if tail.file_start <= rstart {
                            let base_off = (rstart - tail.file_start) as usize;
                            let raw_slice = &tail.as_slice()[base_off..];
                            let slice_off = if capped {
                                let cut = raw_slice.iter().position(|b| *b == b'\n').map_or(raw_slice.len(), |p| p + 1);
                                toff = rstart + cut as u64;
                                base_off + cut
                            } else {
                                base_off
                            };
                            tail_hit = Some(WarmTailHit {
                                tail,
                                ino: tino,
                                offset: toff,
                                corrupt: tcorrupt,
                                slice_off,
                            });
                        }
                    }
                }
            }
        }

        let fallback_buf: Vec<u8>;
        let (ino, offset, mut corrupt, data): ((u64, u64), u64, bool, &[u8]) = if let Some(ref hit) = tail_hit {
            (hit.ino, hit.offset, hit.corrupt, &hit.tail.as_slice()[hit.slice_off..])
        } else {
            let mut file = match File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    self.why = unreadable(&e);
                    return;
                }
            };
            let meta = match file.metadata() {
                Ok(m) => m,
                Err(e) => {
                    self.why = unreadable(&e);
                    return;
                }
            };
            if !meta.is_file() {
                self.why = Some("active transcript unreadable (OSError)".to_string());
                return;
            }
            let (ino, size) = ((meta.dev(), meta.ino()), meta.len());
            let (held, mut offset, mut corrupt) = self.active.get(&path).copied().unwrap_or(((0, 0), 0, false));
            if held != ino || offset > size {
                (offset, corrupt) = (0, false);
            }
            let read_start = if size - offset > cap { size - cap - 1 } else { offset };
            let read = if size - offset > cap {
                // Start one byte early so a cut that lands on a line boundary keeps that line whole.
                let start = size - cap - 1;
                read_at(&mut file, start, cap + 1).map(|data| {
                    let cut = data.iter().position(|b| *b == b'\n').map_or(data.len(), |p| p + 1);
                    offset = start + cut as u64;
                    data[cut..].to_vec()
                })
            } else {
                read_at(&mut file, offset, size - offset)
            };
            fallback_buf = match read {
                Ok(d) => d,
                Err(e) => {
                    self.why = unreadable(&e);
                    return;
                }
            };
            if size >= fleetd_infra::fs::COLD_FADVISE_BYTES && !fallback_buf.is_empty() {
                fleetd_infra::fs::fadvise_dontneed_range(&file, read_start, size.saturating_sub(read_start));
            }
            drop(file);
            (ino, offset, corrupt, &fallback_buf)
        };
        let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        for (_, raw) in lines(data, end) {
            if !raw.windows(HUMAN.len()).any(|w| w == HUMAN) && !raw.windows(QUEUED.len()).any(|w| w == QUEUED) {
                continue;
            }
            let record = match serde_json::from_slice::<Value>(raw) {
                Ok(r @ Value::Object(_)) => r,
                _ => {
                    corrupt = true;
                    continue;
                }
            };
            match reader.backfill_row(&record) {
                Ok(Some(row)) => {
                    self.add(&row, settings, Stands::Transcript);
                }
                Ok(None) => {}
                Err(()) => {
                    self.why = Some("owner provenance unavailable for the active transcript".to_string());
                    return;
                }
            }
        }
        self.active.insert(path, (ino, offset + end as u64, corrupt));
        if corrupt || end < data.len() {
            self.why = Some("active transcript corrupt or incomplete".to_string());
        }
    }

    fn find(&self, span: &str) -> Option<(&Row, usize)> {
        self.find_where(span, &|_| true)
    }

    /// [`Self::find`] among the rows `keep` admits.
    fn find_where(&self, span: &str, keep: &dyn Fn(&Row) -> bool) -> Option<(&Row, usize)> {
        let span = Span::of(span);
        // Any ASCII alphanumeric/underscore run in the first piece must appear verbatim (case-insensitively)
        // in `row.text` because `strip_pasted`, `fold`, and `lower_in_place` never synthesize ASCII alphanumerics
        // (save Unicode U+212A Kelvin sign -> 'k'). Rejects non-matching rows with zero allocations.
        let prefilter = span.first_piece().and_then(longest_ascii_alnum);
        let has_k = prefilter.is_some_and(|n| n.contains(&b'k'));
        let at = |n: usize| {
            let row = &self.every[n];
            if row.stands == Stands::Replaced || self.gone.ids.contains(row.id.as_ref()) || !keep(row) {
                return None;
            }
            if let Some(needle) = prefilter {
                if (!has_k || !row.text.contains('\u{212a}')) && !contains_ascii_ci(row.text.as_bytes(), needle) {
                    return None;
                }
            }
            let low = row.low();
            let at = span.within(&low)?;
            Some((row, low[..at].chars().count()))
        };
        match self.held.may_hold(&span) {
            Some(held) => held.iter().rev().find_map(|n| at(*n as usize)),
            None => self.rows.iter().rev().find_map(|n| at(*n)),
        }
    }

    fn nearest(&self, text: &str, ignore: &HashSet<String>, whose: &Whose) -> Option<(&Row, Vec<String>)> {
        let want: BTreeSet<String> = words(text).into_iter().filter(|w| !ignore.contains(w)).collect();
        if want.is_empty() || self.rows.is_empty() {
            return None;
        }
        let n = self.rows.len() as f64;
        let mut idf: HashMap<&str, f64> = HashMap::with_capacity(want.len());
        let mut want_ids: Vec<(u32, &str, f64)> = Vec::with_capacity(want.len());
        for w in &want {
            let wid = self.vocab.get(w);
            let df = wid.and_then(|id| self.df.get(id as usize).copied()).unwrap_or(0) as f64;
            let score = ((n + 1.0) / (df + 1.0)).ln();
            idf.insert(w.as_str(), score);
            if let Some(id) = wid {
                want_ids.push((id, w.as_str(), score));
            }
        }
        if want_ids.is_empty() {
            return None;
        }
        let lowered = fold(text).to_lowercase();
        let seq = find_words(&lowered);
        let pairs: Vec<(String, f64)> = seq
            .windows(2)
            .filter(|p| want.contains(p[0]) && want.contains(p[1]))
            .map(|p| (format!("{} {}", p[0], p[1]), idf[p[0]] + idf[p[1]]))
            .collect();
        let (mut best, mut score) = (None, 0.0f64);
        for row in self.rows.iter().map(|n| &self.every[*n]).filter(|r| !r.private) {
            let mut got: f64 = want_ids.iter().filter(|(id, _, _)| row.seen.contains(*id)).map(|(_, _, s)| *s).sum();
            if got > 0.0 {
                let own = row.own();
                if !pairs.is_empty() {
                    let low = lower_in_place(own.as_deref().unwrap_or(""));
                    got += pairs.iter().filter(|(pair, _)| low.contains(pair.as_str())).map(|(_, s)| s).sum::<f64>();
                }
                // The proof is asked of a row that would be shown, never of the whole record.
                if got >= score && whose.doubt(&row.speakers, row.judged().as_deref()).is_none() {
                    (best, score) = (Some(row), got); // rows run oldest first, so a tie goes to the newer record
                }
            }
        }
        let best = best?;
        let mut shared: Vec<String> = want_ids
            .iter()
            .filter(|(id, _, _)| best.seen.contains(*id))
            .map(|(_, w, _)| (*w).to_owned())
            .collect();
        shared.sort_by(|a, b| idf[b.as_str()].total_cmp(&idf[a.as_str()]).then_with(|| a.cmp(b)));
        Some((best, shared))
    }
}


fn index_held() -> &'static Mutex<HashMap<PathBuf, (Instant, Index)>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, (Instant, Index)>>> = OnceLock::new();
    HELD.get_or_init(|| {
        fleetd_infra::heap::sweep_static(index_held, |held| prune_idle_map(held, Instant::now()));
        Mutex::default()
    })
}

fn prune_idle_map<V>(held: &mut HashMap<PathBuf, (Instant, V)>, now: Instant) {
    held.retain(|_, (at, _)| now.saturating_duration_since(*at) < IDLE_TTL);
}

pub(crate) fn with_index<R>(path: PathBuf, f: impl FnOnce(&mut Index) -> R) -> R {
    #[cfg(test)]
    if let Some(mut own) = OWN_INDEX.take() {
        let got = in_held(&mut own, path, f);
        OWN_INDEX.set(Some(own));
        return got;
    }
    in_held(&mut index_held().lock().unwrap_or_else(|e| e.into_inner()), path, f)
}

#[cfg(test)]
thread_local!(static OWN_INDEX: std::cell::RefCell<Option<HashMap<PathBuf, (Instant, Index)>>> = const { std::cell::RefCell::new(None) });

/// A test that counts what a growing record costs holds indexes of its own on its thread: in the shared ones a
/// neighbour's seventeenth record empties all of them, and the next read is the whole file.
#[cfg(test)]
pub(crate) fn own_index_for_this_test() {
    OWN_INDEX.set(Some(HashMap::new()));
}

fn in_held<R>(held: &mut HashMap<PathBuf, (Instant, Index)>, path: PathBuf, f: impl FnOnce(&mut Index) -> R) -> R {
    let now = Instant::now();
    prune_idle_map(held, now);
    if !held.contains_key(&path) && held.len() >= HELD_MAX {
        held.clear();
    }
    let entry = held.entry(path.clone()).or_insert_with(|| (now, Index::new(path)));
    entry.0 = now;
    f(&mut entry.1)
}

/// Whether the record holds `id`, withdrawn or not; an error when it does not read, for a writer must not guess.
pub(crate) fn recorded(record: &std::path::Path, settings: &BTreeMap<String, Value>, id: &str) -> Result<bool, ()> {
    with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        match idx.unread {
            Some((kind, _)) if kind != ErrorKind::NotFound => Err(()),
            _ => Ok(idx.torn.as_deref() == Some(id) || idx.ids.get(id).is_some_and(|n| idx.every[*n].stands == Stands::Record)),
        }
    })
}

/// Whether he has a proven word in the record from `since` on, typed in `session` or sent to `seat` from his console, a
/// withdrawn one too: he was here. None when the record does not read; one that is not there holds no word.
pub(crate) fn spoke_since(record: &std::path::Path, settings: &BTreeMap<String, Value>, session: &str, seat: Option<&str>, since: f64) -> Option<bool> {
    with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        if idx.unread.as_ref().is_some_and(|(kind, _)| *kind != ErrorKind::NotFound) {
            return None;
        }
        let here = |r: &Row| r.session() == session || seat.is_some_and(|s| r.to.as_deref() == Some(s));
        Some(idx.every_recorded().any(|r| r.proven && r.epoch.is_some_and(|at| at >= since) && here(r)))
    })
}

/// When he last typed anything to anybody; None where the record holds no word of his or does not read. The held index
/// reads only what was appended, so a prompt pays a stat.
pub(crate) fn newest_word(record: &std::path::Path, settings: &BTreeMap<String, Value>) -> Option<f64> {
    with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        idx.every.iter().rev().find(|r| r.stands == Stands::Record && r.proven && r.heard && !r.tagged).and_then(|r| r.epoch)
    })
}

pub(crate) fn word_counts(record: &std::path::Path, settings: &BTreeMap<String, Value>, wanted: &BTreeSet<String>) -> (usize, HashMap<String, u64>) {
    with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        let mut counts: HashMap<u32, u64> = wanted.iter().filter_map(|w| Some((idx.vocab.get(w)?, 0))).collect();
        let mut n = 0;
        for row in idx.recorded() {
            n += 1;
            for id in row.every_word.as_ref().unwrap_or(&row.seen).iter() {
                if let Some(c) = counts.get_mut(id) { *c += 1; }
            }
        }
        (n, wanted.iter().filter_map(|w| Some((w.clone(), counts[&idx.vocab.get(w)?]))).collect())
    })
}

/// The rows of the record that stand and hold words of his own typing, oldest first, each with its seat and session, and the byte the
/// record was read to.
pub(crate) fn his_rows(record: &std::path::Path, settings: &BTreeMap<String, Value>) -> Result<(Vec<HisRow>, u64), String> {
    let (mut rows, read_to) = with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        if let Some((_, e)) = &idx.unread {
            return Err(format!("the owner's record does not read: {e}"));
        }
        let rows = idx.recorded().filter(|r| r.typed_by_him() && !r.tagged && !r.at.is_empty()).map(|r| {
            let kept = r.kept.as_deref();
            let words = kept.and_then(|k| k.entire.as_deref()).unwrap_or(r.typed()).to_owned();
            let place = kept.and_then(|k| k.place.as_ref()).map(|(file, at)| (file.to_string(), *at));
            let said = Message { id: r.id.to_string(), at: r.at.to_string(), words, end: r.end, private: r.private, place };
            (r.seat.as_deref().map(str::to_owned), r.session.as_deref().map(str::to_owned), said)
        });
        Ok((rows.collect::<Vec<_>>(), idx.offset))
    })?;
    // His words are cut out of a copy, the index free for the next caller.
    rows.retain_mut(|(.., said)| {
        said.words = strip_pasted(&said.words).split_whitespace().collect::<Vec<_>>().join(" ");
        !said.words.is_empty()
    });
    Ok((rows, read_to))
}

/// The record still holds rows an older reader took for the owner's (a relaunch's first turn, a beacon's pasted line): the
/// carry's own readers refuse them, so a row is asked again.
fn machine(words: &str, settings: &BTreeMap<String, Value>) -> bool {
    let one = |w: &str| opens_a_machine_envelope(w) || poster_mark(w) || upkeep_prompt(w, settings);
    one(words) || paste_inner(words).is_some_and(one)
}

fn setting<'a>(ctx: &'a LiveFactContext, key: &str) -> Option<&'a Value> {
    s_get(&ctx.settings, key)
}

fn s_get<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| catalog_default(key))
}

fn s_int(settings: &BTreeMap<String, Value>, key: &str, default: i64) -> i64 {
    s_get(settings, key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(default)
}

fn record_path(ctx: &LiveFactContext) -> PathBuf {
    fleetd_infra::ownerwords::record_path(&ctx.global_dir, ctx.settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), None)
}

const MAX_MISS_MB: i64 = 256;

fn miss_cap_bytes(mb: i64) -> u64 {
    (mb.clamp(1, MAX_MISS_MB) as u64) << 20
}

fn miss_cap(_ctx: &LiveFactContext) -> u64 {
    miss_cap_bytes(QUOTE_MISS_SCAN_MB)
}

fn read_find(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let span = args.get(0).and_then(Value::as_str).ok_or("ownerwords.find wants [span, transcript]")?;
    let transcript = args.get(1).and_then(Value::as_str);
    let width = QUOTE_CONTEXT_CHARS;
    let reader = Ledgers::new(&ctx.global_dir, &ctx.settings);
    let whose = Whose::of(&ctx.global_dir);
    // The words stand in his own prompt before another's, however new that one is.
    let look = |idx: &Index| -> Option<Value> {
        let his = |row: &Row| whose.doubt(&row.speakers, row.judged().as_deref()).is_none();
        // A row that holds the span but is not proven his is ANSWERED as what it is, never read past for another row: the
        // question is whether these words are presented as his, and a row of another's standing in the record is the
        // answer to it. Only a row no one holds is a miss, and a miss is `{hit: null, why: null}`, never the reading of a
        // row that could not be read.
        let (row, at) = idx.find_where(span, &his).or_else(|| idx.find(span))?;
        let doubt = if row.by_phone() { Some("heard by phone, not typed".to_owned()) } else { whose.doubt(&row.speakers, row.judged().as_deref()) };
        let excerpt = if doubt.is_none() { row.shown(at, width) } else { String::new() };
        Some(json!({"id": row.id, "at": row.at, "excerpt": excerpt, "cite": cite(&row.id), "doubt": doubt,
                    "his": doubt.is_none(), "unnamed": row.speakers.is_empty(), "heard": row.by_phone().then(|| fleetd_infra::ownerwords::heard_by_phone(&row.id.chars().take(8).collect::<String>()))}))
    };
    Ok(with_index(record_path(ctx), |idx| {
        idx.refresh(&ctx.settings);
        let mut hit = if idx.rows.is_empty() { None } else { look(idx) };
        // A peer or unnamed row in the record (`his: false`) is still a miss on his own words: read the active
        // transcript before answering with another's row in case the owner just typed the words this turn.
        let proven_his = hit.as_ref().and_then(|v| v.get("his")).and_then(Value::as_bool) == Some(true);
        if !proven_his || idx.why.is_some() {
            idx.refresh_miss(transcript, miss_cap(ctx), &ctx.settings, &reader);
            hit = look(idx);
        }
        // The record's `why` blocks a hit only when the record exists but cannot be trusted (corrupt, unreadable).
        // An absent record ("no record yet") leaves the transcript as the fresher source: the harness re-stamps a
        // delivered prompt as a second `user` record with the same `promptId`, a new `uuid` and `copyOf` the first
        // record's uuid, so inside a re-stamped turn the tail window holds the copy, whose own record the backfill
        // above indexes as the owner's words. When one answered, the hit stands and `why` goes null, so the rule
        // quotes instead of saying UNKNOWN.
        let absent_record = idx.why.as_ref().is_some_and(|w| w.starts_with("no record yet at "));
        match (&idx.why, hit) {
            (Some(why), Some(_)) if !absent_record => json!({"hit": null, "why": why}),
            (_, Some(hit)) => json!({"hit": hit, "why": null}),
            (Some(why), None) => json!({"hit": null, "why": why}),
            (None, None) => json!({"hit": null, "why": null}),
        }
    }))
}

fn ignore_words(_ctx: &LiveFactContext) -> HashSet<String> {
    let mut ignore = HashSet::from(["per".to_string()]);
    for word in QUOTE_SUBJECT_WORDS {
        let word = word.trim_matches(is_py_space).to_lowercase();
        if !word.is_empty() && !word.contains(' ') {
            ignore.insert(format!("{word}'s"));
            ignore.insert(word);
        }
    }
    ignore
}

fn read_nearest(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let sentence = args.get(0).and_then(Value::as_str).ok_or("ownerwords.nearest wants [sentence, width]")?;
    let width = args.get(1).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).ok_or("ownerwords.nearest wants a width")?.max(0) as usize;
    let transcript = ctx.payload.get("transcript_path").and_then(Value::as_str);
    let reader = Ledgers::new(&ctx.global_dir, &ctx.settings);
    let ignore = ignore_words(ctx);
    let whose = Whose::of(&ctx.global_dir);
    Ok(with_index(record_path(ctx), |idx| {
        idx.refresh_miss(transcript, miss_cap(ctx), &ctx.settings, &reader);
        if let Some(why) = &idx.why {
            return json!({"clause": null, "why": why});
        }
        let clause = if idx.rows.is_empty() {
            " His record is empty here (no rows): nothing to compare.".to_string()
        } else {
            match idx.nearest(sentence, &ignore, &whose) {
                None => " No record of his shares a rare word with it.".to_string(),
                Some((row, shared)) => {
                    let own = row.own();
                    let own_str = own.as_deref().unwrap_or("");
                    let low = lower_in_place(own_str);
                    let at = shared.iter().find_map(|w| low.find(w.as_str())).map_or(0, |b| low[..b].chars().count());
                    let short: String = row.id.chars().take(8).collect();
                    let names: Vec<&str> = shared.iter().take(4).map(String::as_str).collect();
                    format!(
                        " Nearest record of his (shares {}): record {short} ({}): \"{}\"",
                        names.join(", "),
                        when(&row.at),
                        excerpt(own_str, at, width)
                    )
                }
            }
        };
        json!({"clause": clause, "why": null})
    }))
}


const K_DIR_ENABLED: &str = "owner_directives.enabled";
const K_DIR_SHOWN: &str = "owner_directives.max_shown";
const K_DIR_AGE: &str = "owner_directives.max_age_h";
/// Character cap per quoted open owner directive excerpt.
const DIR_QUOTE_CHARS: usize = 200;
/// Total character budget for the injected open owner directives block.
const DIR_INJECT_CHARS: usize = 1200;
/// Minimum character length for an owner message to qualify as an open directive.
const DIR_MIN_CHARS: usize = 60;
/// Regex matching directive-like asks in owner messages.
const DIR_ASK_PATTERN: &str = r"(?i)\b(?:you (?:need|should|must|have) to|need you to|please|make sure|go ahead|do(?:n'?t| not)|dont|never|always|stop|start|keep|use|build|fix|port|rewrite|ship|land|cut|delete|remove|add|run|try|switch|move|make|finish|spec|meld)\b";
/// Phrases indicating a seat may be narrowing an owner directive's scope.
const DIR_NARROW_WORDS: &[&str] = &[
    "start with two small", "start small", "only", "defer", "deferred",
    "post-0.1", "after 0.1", "later", "for now", "just a narrow",
    "narrow port", "small safe", "minimal", "limited",
];
/// Phrases indicating the owner asked for broad/ambitious scope.
const DIR_BROAD_WORDS: &[&str] = &[
    "dont be timid", "don't be timid", "do not be timid", "use your whole team",
    "dont limit yourself", "don't limit yourself", "be ambitious", "ambitious",
    "it's a big one", "dont keep things", "don't keep things", "far fewer",
];
/// Shell command prefixes that speak to peers/store (formerly `quote_check.shell_acts`).
const QUOTE_SHELL_ACTS: &[&str] = &["fleet chat post", "fleet chat dm", "fleet dm", "fleet store add", "fleet settings set"];
/// Subagent spawn tool names whose briefs are scanned (formerly `quote_check.spawn_tools`).
const QUOTE_SPAWN_TOOLS: &[&str] = &["Agent", "Task", "Workflow"];
const DIR_TAG: &str = "[fleet owner]";

use fleetd_infra::ownerwords::acts_path;

struct RelayRec {
    source_id: String,
    recipient: String,
    by: String,
    at: String,
    row_id: String,
}

struct DirectivesActs {
    path: PathBuf,
    ino: Option<(u64, u64)>,
    offset: u64,
    sessions: HashMap<String, String>,
    slugs: HashMap<String, String>,
    closed: HashSet<String>,
    relays: HashMap<String, RelayRec>,
}

impl DirectivesActs {
    /// He wrote it to this seat: the row names it, he sent it there from his console, its session is bound to it, or nobody's
    /// session is this one.
    /// `names` are the seat's, former ones too ([`super::seat_names`]): what he wrote it before a rename is still his word to it.
    fn typed_here(&self, row: &Row, names: &[String], session: Option<&str>) -> bool {
        if let Some(to) = &row.to {
            return names.iter().any(|name| to.eq_ignore_ascii_case(name));
        }
        let owner = row.seat.as_deref().or_else(|| row.session.as_deref().and_then(|s| self.sessions.get(s).map(String::as_str)));
        owner.is_some_and(|owner| names.iter().any(|name| name == owner)) || (owner.is_none() && session.is_some() && row.session.as_deref() == session)
    }

    fn new(path: PathBuf) -> Self {
        Self {
            path,
            ino: None,
            offset: 0,
            sessions: HashMap::new(),
            slugs: HashMap::new(),
            closed: HashSet::new(),
            relays: HashMap::new(),
        }
    }

    fn restart(&mut self) {
        *self = Self::new(std::mem::take(&mut self.path));
    }

    fn refresh(&mut self) {
        let mut file = match open_no_follow(&self.path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if self.offset > 0 || self.ino.is_some() {
                    self.restart();
                }
                return;
            }
            Err(_) => return,
        };
        let Ok(meta) = file.metadata() else { return };
        let key = (meta.dev(), meta.ino());
        if self.ino != Some(key) || meta.len() < self.offset {
            self.restart();
            self.ino = Some(key);
        }
        if meta.len() == self.offset {
            return;
        }
        let Ok(data) = read_at(&mut file, self.offset, meta.len() - self.offset) else { return };
        let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        for (_, raw) in lines(&data, end).filter(|(_, l)| !l.is_empty()) {
            let Ok(Value::Object(line)) = serde_json::from_slice::<Value>(raw) else { continue };
            let Some(act) = line.get("act").and_then(Value::as_str) else { continue };
            match act {
                "bind" => {
                    if let (Some(sess), Some(seat)) = (
                        line.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    ) {
                        self.sessions.insert(sess.to_string(), seat.to_string());
                    }
                }
                "slug" => {
                    if let (Some(id), Some(slug)) = (
                        line.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("slug").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    ) {
                        self.slugs.insert(id.to_string(), slug.to_string());
                    }
                }
                "close" => {
                    if let Some(id) = line.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        self.closed.insert(id.to_string());
                    }
                }
                "reopen" => {
                    if let Some(id) = line.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        self.closed.remove(id);
                    }
                }
                "relay" => {
                    if let (Some(id), Some(source_id), Some(recipient), Some(by), Some(row_id)) = (
                        line.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("source_id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("recipient").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("by").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        line.get("relay_row_id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    ) {
                        let at = line.get("at").and_then(Value::as_str).unwrap_or("").to_string();
                        self.relays.entry(id.to_string()).or_insert(RelayRec {
                            source_id: source_id.to_string(),
                            recipient: recipient.to_string(),
                            by: by.to_string(),
                            at,
                            row_id: row_id.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        self.offset += end as u64;
    }
}


fn acts_held() -> &'static Mutex<HashMap<PathBuf, (Instant, DirectivesActs)>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, (Instant, DirectivesActs)>>> = OnceLock::new();
    HELD.get_or_init(|| {
        fleetd_infra::heap::sweep_static(acts_held, |held| prune_idle_map(held, Instant::now()));
        Mutex::default()
    })
}

fn with_acts<R>(path: PathBuf, f: impl FnOnce(&mut DirectivesActs) -> R) -> R {
    let now = Instant::now();
    let mut held = acts_held().lock().unwrap_or_else(|e| e.into_inner());
    prune_idle_map(&mut held, now);
    if !held.contains_key(&path) && held.len() >= HELD_MAX {
        held.clear();
    }
    let entry = held.entry(path.clone()).or_insert_with(|| (now, DirectivesActs::new(path)));
    entry.0 = now;
    f(&mut entry.1)
}

pub(super) struct OpenDirective {
    pub(super) id: String,
    pub(super) at: f64,
    pub(super) words: String,
    pub(super) slug: String,
    pub(super) relay: Option<Relay>,
}

/// A proven message the owner typed to this seat/session (used by `directive_results` to tell when
/// his next message quotes or answers a ready directive result).
pub(super) struct OwnerMessage {
    pub(super) id: String,
    pub(super) at: f64,
    pub(super) text: String,
}

/// Proven owner messages typed to `seat`/`session` at or after `floor`.
pub(super) fn owner_messages_since(
    ctx: &LiveFactContext,
    seat: Option<&str>,
    floor: f64,
) -> Vec<OwnerMessage> {
    let rec_path = record_path(ctx);
    let sidecar = acts_path(&rec_path);
    let session = ctx.session_id();
    let now = ctx.now_epoch;
    let names = super::seat_names(&ctx.global_dir, ctx.front_state_root(), seat);
    with_index(rec_path, |idx| {
        idx.refresh(&ctx.settings);
        with_acts(sidecar, |acts| {
            acts.refresh();
            idx.rows
                .iter()
                .map(|&pos| &idx.every[pos])
                .filter(|row| row.proven && acts.typed_here(row, &names, session))
                .filter_map(|row| {
                    let at = UtcTimestamp::parse_iso_utc(&row.at)?.as_unix_f64();
                    (at >= floor && at <= now + 300.0).then(|| OwnerMessage {
                        id: row.id.to_string(),
                        at,
                        text: row.body().into_owned(),
                    })
                })
                .collect()
        })
    })
}

/// Who relayed an owner's words to this seat, from which of his records, on which chat row.
pub(super) struct Relay {
    pub(super) by: String,
    pub(super) source_id: String,
    pub(super) row_id: String,
    pub(super) at: String,
}

fn setting_bool(ctx: &LiveFactContext, key: &str, default: bool) -> bool {
    setting(ctx, key).and_then(Value::as_bool).unwrap_or(default)
}

fn setting_words(ctx: &LiveFactContext, key: &str) -> Vec<String> {
    setting(ctx, key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn asks(words: &str, min_chars: usize, re: &Regex) -> bool {
    if words.chars().count() < min_chars {
        return false;
    }
    let bytes = words.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && !matches!(bytes[i], b'.' | b'!' | b'?') {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b'.' | b'!' | b'?') {
            i += 1;
        }
        let sent = &words[start..i];
        if !sent.trim_end().ends_with('?') && re.is_match(sent) {
            return true;
        }
    }
    false
}

fn is_word_or_apos(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

fn is_word_or_dash(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn preceded_by_negation(low: &str, start: usize) -> bool {
    let mut from = start.saturating_sub(8);
    while from < start && !low.is_char_boundary(from) {
        from += 1;
    }
    let slice = &low[from..start];
    let trimmed = slice.trim_end_matches(is_py_space);
    if trimmed.len() == slice.len() {
        return false;
    }
    for neg in ["not", "no", "never"] {
        if let Some(before) = trimmed.strip_suffix(neg) {
            if before.chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_') {
                return true;
            }
        }
    }
    false
}

fn find_phrase(words: &str, phrases: &[String], skip_negated: bool) -> Option<usize> {
    let low = lower_in_place(words);
    for raw in phrases {
        let p = fold(raw).to_lowercase();
        if p.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(rel) = low[from..].find(&p) {
            let start = from + rel;
            let end = start + p.len();
            let left_ok = low[..start].chars().next_back().is_none_or(|c| !is_word_or_apos(c));
            let right_ok = low[end..].chars().next().is_none_or(|c| !is_word_or_apos(c));
            if left_ok && right_ok && (!skip_negated || !preceded_by_negation(&low, start)) {
                return Some(low[..start].chars().count());
            }
            from = end;
        }
    }
    None
}

fn names_slug(text: &str, slug: &str) -> bool {
    let low = text.to_lowercase();
    let needle = slug.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(rel) = low[from..].find(&needle) {
        let start = from + rel;
        let end = start + needle.len();
        let left_ok = low[..start].chars().next_back().is_none_or(|c| !is_word_or_dash(c));
        let right_ok = low[end..].chars().next().is_none_or(|c| !is_word_or_dash(c));
        if left_ok && right_ok {
            return true;
        }
        from = end;
    }
    false
}

fn directive_quote(words: &str, width: usize, around: Option<usize>) -> String {
    let chars: Vec<char> = words.chars().collect();
    if chars.len() <= width {
        return words.to_string();
    }
    let span = width.saturating_sub(2);
    let start = around.map_or(0, |a| a.saturating_sub(width / 3));
    let end = chars.len().min(start.saturating_add(span));
    let start = end.saturating_sub(span);
    let mid: String = chars[start..end].iter().collect();
    let mut out = String::new();
    if start > 0 {
        out.push('\u{2026}');
    }
    out.push_str(mid.trim());
    if end < chars.len() {
        out.push('\u{2026}');
    }
    out
}

/// The owner directive id a line prints: a record UUID's first two groups (`a59193fa-1405`). It carries the dash
/// that routes `fleet chat ack <id> done` to the directive and not to a chat row (fleetd-chat ackop
/// `owner_directive_call`); the first group alone is a chat row id's shape too.
const SHOWN_ID: usize = 13;

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The newest words he wrote to this seat, no older than a directive stays open: their id as a line prints it, when, and what.
pub(crate) fn newest_here(ctx: &LiveFactContext, seat: &str) -> Option<(String, f64, String)> {
    let horizon = s_int(&ctx.settings, K_DIR_AGE, 720).max(1) as f64 * 3600.0;
    let record = record_path(ctx);
    let sidecar = acts_path(&record);
    let names = super::seat_names(&ctx.global_dir, ctx.front_state_root(), Some(seat));
    with_index(record, |idx| {
        idx.refresh(&ctx.settings);
        with_acts(sidecar, |acts| {
            acts.refresh();
            idx.rows.iter().map(|&pos| &idx.every[pos])
                .filter(|row| row.proven && !row.body().trim().is_empty() && acts.typed_here(row, &names, ctx.session_id()))
                .filter_map(|row| Some((row, UtcTimestamp::parse_iso_utc(&row.at)?.as_unix_f64())))
                .filter(|(_, at)| (-300.0..=horizon).contains(&(ctx.now_epoch - at)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(row, at)| (take_chars(&row.id, SHOWN_ID), at, row.body().into_owned()))
        })
    })
}

fn open_directives(
    settings: &BTreeMap<String, Value>,
    rec_path: PathBuf,
    now: f64,
    seat: Option<&str>,
    names: &[String],
    session: Option<&str>,
) -> (Vec<OpenDirective>, bool) {
    let horizon = s_int(settings, K_DIR_AGE, 720).max(1) as f64 * 3600.0;
    let min_chars = DIR_MIN_CHARS;
    let max_shown = s_int(settings, K_DIR_SHOWN, 10).max(0) as usize;
    let ask_re = py_regex(DIR_ASK_PATTERN).ok();
    let sidecar = acts_path(&rec_path);

    with_index(rec_path, |idx| {
        idx.refresh(settings);
        with_acts(sidecar, |acts| {
            acts.refresh();
            let bind_needed = match (seat, session) {
                (Some(st), Some(sid)) => acts.sessions.get(sid).map(String::as_str) != Some(st),
                _ => false,
            };
            let mut found = Vec::new();
            let mut by_id: HashMap<&str, &Row> = HashMap::new();
            // One owner prompt the record holds twice (fleetd_infra::ownerwords::twin_key: its stamp and words, in one
            // session or replayed into a resumed one) is one directive: a close of either row closes it, and it is shown once.
            let twin = |row: &Row| fleetd_infra::ownerwords::twin_key(&row.at, &row.flat());
            let closed_twins: HashSet<String> = idx
                .rows
                .iter()
                .map(|&pos| &idx.every[pos])
                .filter(|row| acts.closed.contains(row.id.as_ref()))
                .filter_map(twin)
                .collect();
            let mut shown_twins: HashSet<String> = HashSet::new();
            for &pos in &idx.rows {
                let row = &idx.every[pos];
                by_id.insert(row.id.as_ref(), row);
                let Some(at) = UtcTimestamp::parse_iso_utc(&row.at).map(UtcTimestamp::as_unix_f64) else {
                    continue;
                };
                if now - at > horizon || at - now > 300.0 {
                    continue;
                }
                if !row.proven || !acts.typed_here(row, names, session) || acts.closed.contains(row.id.as_ref()) {
                    continue;
                }
                if let Some(key) = twin(row) {
                    if closed_twins.contains(&key) || !shown_twins.insert(key) {
                        continue;
                    }
                }
                let words = row.body();
                if ask_re.as_ref().is_some_and(|re| asks(&words, min_chars, re)) {
                    let slug = acts
                        .slugs
                        .get(row.id.as_ref())
                        .cloned()
                        .unwrap_or_else(|| take_chars(&row.id, 6));
                    found.push(OpenDirective {
                        id: row.id.to_string(),
                        at,
                        words: words.into_owned(),
                        slug,
                        relay: None,
                    });
                }
            }
            if !names.is_empty() {
                for (rid, rec) in &acts.relays {
                    if !names.contains(&rec.recipient) || acts.closed.contains(rid) {
                        continue;
                    }
                    let Some(src) = by_id.get(rec.source_id.as_str()) else { continue };
                    let Some(at) = UtcTimestamp::parse_iso_utc(&rec.at).map(UtcTimestamp::as_unix_f64) else {
                        continue;
                    };
                    if now - at > horizon || at - now > 300.0 {
                        continue;
                    }
                    let words = src.body();
                    if words.is_empty() || !src.proven {
                        continue;
                    }
                    let slug = acts
                        .slugs
                        .get(rid)
                        .cloned()
                        .unwrap_or_else(|| take_chars(rid, 10));
                    found.push(OpenDirective {
                        id: rid.clone(),
                        at,
                        words: words.into_owned(),
                        slug,
                        relay: Some(Relay {
                            by: rec.by.clone(),
                            source_id: rec.source_id.clone(),
                            row_id: rec.row_id.clone(),
                            at: rec.at.clone(),
                        }),
                    });
                }
            }
            found.sort_by(|a, b| b.at.total_cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
            found.truncate(max_shown);
            (found, bind_needed)
        })
    })
}

/// `directives.prompt_lines` directly from `owner-words.jsonl` + `owner-words.directives.jsonl`.
pub(crate) fn directives_prompt_lines(ctx: &LiveFactContext, seat: Option<&str>) -> Value {
    if !setting_bool(ctx, K_DIR_ENABLED, true) || ctx.sidechain_agent().is_some() {
        return json!({ "text": "", "ids": [] });
    }
    directives_text(ctx, record_path(ctx), seat)
}

/// The ids of every directive of his that is still open, whichever seat holds it and however old: an ask by the directives'
/// own pattern that no act closed (crate::secondtime asks whether a repeat is one of them), in a row a trusted source gives
/// to him (`fleetd_infra::ownerwords::attributed`), as the readers beside it ask.
pub(crate) fn open_directive_ids(settings: &BTreeMap<String, Value>, record: &std::path::Path) -> std::collections::BTreeSet<String> {
    let min_chars = DIR_MIN_CHARS;
    let Ok(re) = py_regex(DIR_ASK_PATTERN) else { return Default::default() };
    with_index(record.to_path_buf(), |idx| {
        idx.refresh(settings);
        with_acts(acts_path(record), |acts| {
            acts.refresh();
            idx.rows.iter().map(|&pos| &idx.every[pos]).filter(|row| row.proven && !acts.closed.contains(row.id.as_ref()) && asks(&row.body(), min_chars, &re))
                .map(|row| row.id.to_string()).collect()
        })
    })
}

/// Relayed owner directives one compaction carries.
const CARRY_RELAYS_MAX: u64 = 64;

/// The open directives others relayed to `recipient`, as the compaction carry keeps them: a reminder with its source, never
/// the owner's own word to this seat. The record is the one `fleet chat post --relay-owner` writes (fleetd-chat ownerrelay).
pub(crate) fn relayed_directives(
    global_dir: &std::path::Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    recipient: &str,
) -> Vec<Value> {
    if !s_get(settings, K_DIR_ENABLED).and_then(Value::as_bool).unwrap_or(true) {
        return Vec::new();
    }
    let rec = fleetd_infra::ownerwords::record_path(global_dir, settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), None);
    let mut settings = settings.clone();
    settings.insert(K_DIR_SHOWN.into(), Value::from(CARRY_RELAYS_MAX));
    let names = super::seat_names(global_dir, &global_dir.join("fleetd-front"), Some(recipient));
    let (open, _) = open_directives(&settings, rec, now, Some(recipient), &names, None);
    open.into_iter()
        .filter_map(|d| {
            let relay = d.relay?;
            Some(json!({
                "kind": "relayed_reminder", "reminder_id": d.id, "relay_row_id": relay.row_id, "source_owner_id": relay.source_id,
                "source_text": d.words, "authenticated_sender": relay.by, "recipient": recipient, "relayed_at": relay.at,
                "direct_owner_authority": false, "closes_source": false,
            }))
        })
        .collect()
}

/// The seat's open directives, newest first, at most `max`, each whole (slug, id, epoch, words): the aftlog's open asks
/// (crate::aftlog), read from the same record and sidecar as the prompt's owner-directives lines.
pub(crate) fn open_directives_verbatim(
    global_dir: &std::path::Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    seat: Option<&str>,
    session: Option<&str>,
    max: usize,
) -> Vec<(String, String, f64, String)> {
    if !s_get(settings, K_DIR_ENABLED).and_then(Value::as_bool).unwrap_or(true) {
        return Vec::new();
    }
    let mut settings = settings.clone();
    settings.insert(K_DIR_SHOWN.into(), Value::from(max as u64));
    let rec = fleetd_infra::ownerwords::record_path(global_dir, settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), None);
    let names = super::seat_names(global_dir, &global_dir.join("fleetd-front"), seat);
    open_directives(&settings, rec, now, seat, &names, session).0.into_iter().map(|d| (d.slug, d.id, d.at, d.words)).collect()
}

/// The ids of his own directives the prompt shows this seat as open, newest first.
pub(crate) fn shown_directives(global_dir: &std::path::Path, settings: &BTreeMap<String, Value>, now: f64, seat: Option<&str>, session: &str) -> Vec<String> {
    let max = s_int(settings, K_DIR_SHOWN, 10).max(0) as usize;
    open_directives_verbatim(global_dir, settings, now, seat, Some(session), max).into_iter().map(|d| d.1).filter(|id| !id.starts_with("rel-")).collect()
}

fn directives_text(ctx: &LiveFactContext, rec_path: PathBuf, seat: Option<&str>) -> Value {
    let now = ctx.now_epoch;
    let session = ctx.session_id();
    let names = super::seat_names(&ctx.global_dir, ctx.front_state_root(), seat);
    let (shown, bind_needed) = open_directives(&ctx.settings, rec_path, now, seat, &names, session);
    if shown.is_empty() {
        return json!({ "text": "", "ids": [], "bind": bind_needed });
    }
    let ready = super::directive_results::ready_results_for(ctx, seat, &shown);
    let cap = DIR_INJECT_CHARS;
    let quote_chars = DIR_QUOTE_CHARS;
    let broad: Vec<String> = DIR_BROAD_WORDS.iter().map(|s| (*s).to_owned()).collect();
    let head = format!(
        "{DIR_TAG} Open directives, his words, newest first; a passive headline names a [slug] only when its state changed since the last headline, else . stands. Close with evidence: fleet store get hook:owner-directives."
    );
    let mut lines = vec![head];
    let mut used = lines[0].chars().count();
    let mut ids = Vec::new();
    for d in &shown {
        let hit = find_phrase(&d.words, &broad, false);
        let ex = directive_quote(&d.words, quote_chars, hit);
        let age = crate::settle::ownerask::oa_age(now - d.at);
        let status = ready.get(&d.id).map_or("closed by: nothing yet", String::as_str);
        let line = match &d.relay {
            Some(relay) => format!(
                "- [{}] {} [RELAYED by {} from {}], {} ago: \"{}\" {status}",
                d.slug,
                take_chars(&d.id, 10),
                relay.by,
                take_chars(&relay.source_id, 8),
                age,
                ex
            ),
            None => format!(
                "- [{}] {}, {} ago: \"{}\" {status}",
                d.slug,
                take_chars(&d.id, SHOWN_ID),
                age,
                ex
            ),
        };
        let len = line.chars().count();
        if used + 1 + len > cap {
            break;
        }
        lines.push(line);
        ids.push(Value::String(d.id.clone()));
        used += 1 + len;
    }
    if lines.len() == 1 {
        return json!({ "text": "", "ids": [], "bind": bind_needed });
    }
    json!({ "text": lines.join("\n"), "ids": ids, "bind": bind_needed })
}

/// The open directives' lines inside a prompt note (`directives_text` wrote them) and what they say, without the age: a
/// directive that only grew older is the same directive (crate::chains holds an unchanged list back on a notice).
pub(crate) fn directives_in(note: &str) -> Option<(std::ops::Range<usize>, String)> {
    let head = format!("{DIR_TAG} Open directives, ");
    let start = if note.starts_with(&head) { 0 } else { note.find(&format!("\n{head}"))? + 1 };
    let (mut end, mut said) = (start, String::new());
    for (n, line) in note[start..].split_inclusive('\n').enumerate() {
        if n > 0 && !line.starts_with("- [") {
            break;
        }
        end += line.len();
        let line = line.trim_end();
        match line.split_once(" ago: \"").and_then(|(lead, words)| Some((lead.rsplit_once(", ")?.0, words))) {
            Some((who, words)) if n > 0 => said.push_str(&format!("{who}\0{words}\n")),
            _ => said.push_str(line),
        }
    }
    Some((start..end, said))
}

fn collect_strings(v: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 6 {
        return;
    }
    match v {
        Value::String(s) if !s.is_empty() => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_strings(item, depth + 1, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                collect_strings(val, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn act_text(ctx: &LiveFactContext) -> Option<String> {
    let tool = ctx.scalars.tool.as_str()?;
    let tin = ctx.payload.get("tool_input").and_then(Value::as_object);
    if matches!(tool, "Bash" | "Monitor") {
        let acts = QUOTE_SHELL_ACTS;
        if acts.is_empty() {
            return None;
        }
        let cmd_str = ctx.scalars.command.as_deref().unwrap_or("");
        if !acts.iter().any(|lead| lead.split_whitespace().next().is_some_and(|w| cmd_str.contains(w))) {
            return None;
        }
        let read = ctx.shell_read().ok()?;
        let mut sent = Vec::new();
        for cmd in &read.commands {
            let argv: Vec<&str> = cmd.words.iter().map(|w| w.text.as_str()).collect();
            if argv.is_empty() {
                continue;
            }
            let joined = argv.join(" ");
            if acts.iter().any(|a| names_slug(&joined, a)) {
                let spoken: Vec<&str> = argv[1..].iter().copied().filter(|w| w.trim().contains(' ')).collect();
                if spoken.is_empty() {
                    sent.push(argv[1..].join(" "));
                } else {
                    sent.push(spoken.join("\n"));
                }
                if let Some((body, _)) = &cmd.stdin_body {
                    sent.push(body.clone());
                }
            }
        }
        return (!sent.is_empty()).then(|| sent.join("\n"));
    }
    if QUOTE_SPAWN_TOOLS.contains(&tool) {
        let mut parts = Vec::new();
        if let Some(m) = tin {
            for val in m.values() {
                collect_strings(val, 0, &mut parts);
            }
        }
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    None
}

fn scope_note_already_said(ctx: &LiveFactContext, session: &str, steer: &str) -> bool {
    let seg: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    let trimmed = seg.trim_matches('.');
    let safe = if trimmed.is_empty() { "default" } else { trimmed };
    let path = ctx.state_root.join(".state/scope-notes").join(format!("{safe}.json"));
    super::seat::read_json_cached(&path)
        .ok()
        .flatten()
        .and_then(|d| d.get("entries").and_then(Value::as_array).cloned())
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                e.get("steer").and_then(Value::as_str) == Some(steer)
                    && e.get("agent").and_then(Value::as_str).is_none()
            })
        })
}

/// `directives.scope_note` directly from `owner-words.jsonl` + `owner-words.directives.jsonl`.
pub(crate) fn directives_scope_note(ctx: &LiveFactContext, seat: Option<&str>) -> Value {
    if !setting_bool(ctx, K_DIR_ENABLED, true) || ctx.sidechain_agent().is_some() {
        return Value::Null;
    }
    let Some(raw_text) = act_text(ctx) else { return Value::Null };
    let folded = fold(&raw_text);
    let narrow_words: Vec<String> = DIR_NARROW_WORDS.iter().map(|s| (*s).to_owned()).collect();
    let Some(narrow_at) = find_phrase(&folded, &narrow_words, true) else { return Value::Null };
    let broad_words: Vec<String> = DIR_BROAD_WORDS.iter().map(|s| (*s).to_owned()).collect();
    let session = ctx.session_id();
    let names = super::seat_names(&ctx.global_dir, ctx.front_state_root(), seat);
    let (shown, _) = open_directives(&ctx.settings, record_path(ctx), ctx.now_epoch, seat, &names, session);
    let low_text = raw_text.to_lowercase();
    for d in &shown {
        let short_id = take_chars(&d.id, 8).to_lowercase();
        if !low_text.contains(&short_id) && !names_slug(&raw_text, &d.slug) {
            continue;
        }
        let Some(broad_at) = find_phrase(&d.words, &broad_words, false) else { continue };
        let said = directive_quote(&folded, 90, Some(narrow_at));
        let his = directive_quote(&d.words, 90, Some(broad_at));
        let line = format!(
            "{DIR_TAG} scope: this act says \"{said}\" about [{}]; his words ({}) say \"{his}\". It goes on; say why you narrowed his directive, or widen the work.",
            d.slug,
            take_chars(&d.id, SHOWN_ID),
        );
        let steer = format!("owner-directives.scope.{}", &sha256_hex(line.as_bytes())[..12]);
        if let Some(sid) = session {
            if scope_note_already_said(ctx, sid, &steer) {
                return Value::Null;
            }
            return json!({ "line": line, "session": sid, "agent": Value::Null, "steer": steer });
        }
        return Value::String(line);
    }
    Value::Null
}

fleetd_infra::heap_size!(Index; path, head, every, rows, held, ids, torn, vocab, df, why, before, active, gone);

fleetd_infra::heap_size!(Withdrawals; path, ids, why);

fleetd_infra::heap_size!(Row; id, at, seat, session, to, speakers, text, seen, every_word, kept);

fleetd_infra::heap_size!(WordVocab; ids);

impl fleetd_infra::heap::HeapSize for SeenIds {
    fn heap_bytes(&self) -> usize {
        self.0.len().saturating_mul(std::mem::size_of::<u32>())
    }
}

fleetd_infra::heap_size!(Kept; entire, place);

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn a_private_message_is_found_by_its_quote_and_none_of_its_words_are_shown() {
        let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
        let row = |id: &str, room: &str, text: &str| json!({"id": id, "at": "2026-12-22T00:00:00Z", "speaker": "default", "speaker_by": "console",
            "place": {"room": room, "record": id}, "text": text}).as_object().unwrap().clone();
        let whose = Whose::of(std::path::Path::new("/nonexistent"));
        // Other prompts, so that a shared word weighs something.
        for (id, text) in [("cccccccc", "water the tomatoes"), ("dddddddd", "shade them at noon"), ("eeeeeeee", "paint the shed")] {
            assert!(idx.add(&row(id, "general", text), &BTreeMap::new(), Stands::Record));
        }
        assert!(idx.add(&row("aaaaaaaa", "dm-seat-a", "never tell: the quetzal ledger stays closed"), &BTreeMap::new(), Stands::Record));
        let (hit, at) = idx.find("quetzal ledger stays closed").expect("the seat that has the message may quote it");
        let told = hit.shown(at, 300);
        assert!(told.contains("private message") && !told.contains("never") && !told.contains("quetzal"), "{told}");
        assert!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).is_none(), "another seat was shown a private message");
        assert!(idx.add(&row("bbbbbbbb", "general", "open the quetzal ledger"), &BTreeMap::new(), Stands::Record));
        assert_eq!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).unwrap().0.shown(0, 300), "open the quetzal ledger");
    }

    // danger: login: words sent to one seat, or from a device he never listed, would stand as typed at another
    #[test]
    fn a_console_message_is_typed_here_at_the_seat_he_sent_it_to_alone() {
        let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
        for (id, device, to) in [("dm", "listed", Some("Seat-A")), ("login", "login", Some("seat-a")), ("room", "listed", None)] {
            assert!(idx.add(json!({"id": id, "at": "2026-12-24T20:00:00Z", "seat": null, "session": null, "to": to, "speaker_by": "console", "device": device,
                "place": {"room": "x", "record": id}, "text": "water the beds"}).as_object().unwrap(), &BTreeMap::new(), Stands::Record));
        }
        let acts = DirectivesActs::new(PathBuf::from("/nonexistent/acts.jsonl"));
        let here = |seat: &str| -> Vec<&str> { idx.every.iter().filter(|r| acts.typed_here(r, &[seat.to_owned()], Some("s-1"))).map(|r| r.id.as_ref()).collect() };
        assert_eq!((here("seat-a"), here("seat-b")), (vec!["dm"], vec![]));
    }

    #[test]
    fn a_quote_is_looked_up_at_the_same_cost_however_long_the_record_is() {
        let held = |rows: usize| {
            let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
            for n in 0..rows {
                let row = json!({"id": format!("id{n}"), "at": "2026-12-22T00:00:00Z", "text": format!("prompt {n}: water bed number{n} at noon and leave the shed open")});
                assert!(idx.add(row.as_object().unwrap(), &BTreeMap::new(), Stands::Record));
            }
            idx
        };
        let cost = |idx: &Index| {
            let hit = format!("er bed number{} at no", idx.every.len() / 2);
            let once = || {
                let from = fleetd_infra::time::thread_cpu().unwrap();
                for _ in 0..50 {
                    assert_eq!(idx.find(&hit).map(|(row, _)| row.id.as_ref()), Some(format!("id{}", idx.every.len() / 2).as_str()));
                    assert!(idx.find("never let a purple walrus drive it").is_none());
                }
                fleetd_infra::time::thread_cpu().unwrap() - from
            };
            (0..5).map(|_| once()).min().unwrap()
        };
        let (short, long) = (held(400), held(12_800));
        assert_eq!(long.find("at noon").map(|(row, _)| row.id.as_ref()), Some("id12799"), "the newest, and a quote of two words is still found");
        let (few, many) = (cost(&short), cost(&long));
        assert!(many < few * 4, "a record 32 times as long made a lookup cost {many:?}, against {few:?}");
    }

    #[test]
    fn miss_cap_bytes_clamps_extreme_values_without_shift_overflow() {
        assert_eq!(miss_cap_bytes(i64::MAX), (MAX_MISS_MB as u64) << 20);
        assert_eq!(miss_cap_bytes(1 << 44), (MAX_MISS_MB as u64) << 20);
        assert_eq!(miss_cap_bytes(0), 1 << 20);
        assert_eq!(miss_cap_bytes(-10), 1 << 20);
        assert_eq!(miss_cap_bytes(8), 8 << 20);
    }

    #[test]
    fn directive_quote_handles_extreme_around_offset_without_overflow() {
        let text = "a".repeat(200);
        let q = directive_quote(&text, 40, Some(usize::MAX));
        assert!(!q.is_empty());
    }

    /// A quote he just typed is found in the live transcript before the record has it; the one index must still say that the
    /// record lacks it, or its writer keeps nothing.
    // danger: lost-data: the owner's prompt is never written to his record
    #[test]
    fn a_row_read_off_a_transcript_is_not_in_the_record_until_the_record_has_it() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-ownerwords-transcript-row-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (path, none) = (dir.join("owner-words.jsonl"), BTreeMap::new());
        let mut row = json!({"id": "aaaaaaaa-0000", "at": "2026-12-27T00:00:00Z", "session": "s-1", "text": "water the quetzal beds"});
        std::fs::write(&path, "{\"id\": \"bbbbbbbb-0000\", \"text\": \"paint the shed\"}\n").unwrap();
        with_index(path.clone(), |idx| {
            idx.refresh(&none);
            idx.add(row.as_object().unwrap(), &none, Stands::Transcript)
        });
        let asked = || (recorded(&path, &none, "aaaaaaaa-0000"), word_counts(&path, &none, &["quetzal".to_owned()].into()).0);
        assert_eq!(asked(), (Ok(false), 1));
        row["seat"] = json!("seat-a");
        writeln!(OpenOptions::new().append(true).open(&path).unwrap(), "{row}").unwrap();
        assert_eq!(asked(), (Ok(true), 2));
        let found = with_index(path.clone(), |idx| (idx.rows.len(), idx.find("the quetzal beds").and_then(|(r, _)| r.seat.clone())));
        assert_eq!(found, (2, Some("seat-a".into())), "the record's own row stands, once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: a prompt no person is proven to have typed is counted among the owner's open directives
    #[test]
    fn an_open_directive_id_is_only_a_row_proven_to_be_his() {
        let dir = std::env::temp_dir().join(format!("g5-ownerwords-open-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ask = "please make sure you keep the made-up ledger report running from end to end every day";
        let his = json!({"id": "11111111-0000", "at": "2026-12-23T00:00:00Z", "seat": "seat-a", "session": "sess-1", "text": ask});
        let program = json!({"id": "22222222-0000", "at": "2026-12-23T00:00:00Z", "seat": "seat-a", "session": "sess-1", "text": format!("[fleet lead seat-a, typed by its script] {ask}")});
        let path = dir.join("owner-words.jsonl");
        std::fs::write(&path, format!("{his}\n{program}\n")).unwrap();
        let ids = open_directive_ids(&BTreeMap::new(), &path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ids.contains("11111111-0000") && !ids.contains("22222222-0000"), "{ids:?}");
    }

    // danger: release: hooks.ownerwords.index held 41.1 MiB on a 7.7 MiB (4.7 MiB text) owner-words.jsonl, pushing
    // fleetd over box_fleetd_mb (2500 MiB) because Row.seen stored per-row BTreeSet<String> plus duplicate own/low copies.
    #[test]
    fn ownerwords_index_heap_stays_compact_and_preserves_nearest_find_withdraw() {
        use fleetd_infra::heap::HeapSize;
        let dir = std::env::temp_dir().join(format!("g5-ownerwords-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("owner-words.jsonl");
        let mut idx = Index::new(rec.clone());
        let mut raw_text_bytes = 0usize;
        for n in 0..3_000usize {
            let text = format!(
                "please review scheduler module{m} worker{w} lane{n} budget memory limit cache index quota threshold retry timeout backoff monitor alert status check deploy verify green build test suite",
                m = n % 97,
                w = n % 53,
            );
            raw_text_bytes += text.len();
            let row = json!({
                "id": format!("row-{n:05}"),
                "at": format!("2026-12-24T12:{:02}:{:02}Z", (n / 60) % 60, n % 60),
                "seat": "fleet-demomc",
                "session": "sess-main",
                "speaker": "default",
                "speaker_by": "console",
                "place": {"room": "general", "record": format!("row-{n:05}")},
                "text": text,
            });
            assert!(idx.add(row.as_object().unwrap(), &BTreeMap::new(), Stands::Record));
        }
        idx.every.shrink_to_fit();
        idx.rows.shrink_to_fit();
        idx.df.shrink_to_fit();
        idx.held.shrink_to_fit();
        idx.vocab.shrink_to_fit();
        idx.ids.shrink_to_fit();
        let heap = idx.heap_bytes();
        // Before interning Row.seen / deduplicating own & low & compacting WordIndex, 3,000 rows took ~8.8 MiB (>15x raw text).
        assert!(
            heap < raw_text_bytes * 5,
            "ownerwords Index heap_bytes ({heap} B) exceeded 5x raw text ({raw_text_bytes} B); ratio={:.2}x",
            heap as f64 / raw_text_bytes as f64
        );
        // Functional parity: find, nearest (rare-word + adjacent-pair), and withdraw df update.
        let whose = Whose::of(&dir);
        assert_eq!(idx.find("worker15 lane1234 budget").map(|(r, _)| &*r.id), Some("row-01234"));
        let (hit, shared) = idx
            .nearest("lane1234 budget memory check", &HashSet::new(), &whose)
            .expect("nearest finds unique lane1234");
        assert_eq!(&*hit.id, "row-01234");
        assert_eq!(shared.first().map(String::as_str), Some("lane1234"), "rarest word first: {shared:?}");
        // Withdraw row-01234 and verify both find and nearest drop it cleanly.
        std::fs::write(withdrawn_path(&rec), "{\"id\":\"row-01234\",\"act\":\"withdraw\"}\n").unwrap();
        idx.withdraw();
        assert!(idx.find("lane1234 budget").is_none());
        let after = idx.nearest("lane1234", &HashSet::new(), &whose);
        assert!(after.is_none(), "withdrawn row must not match nearest");
        // 10-minute idle eviction drops untouched entries without disturbing active siblings.
        let mut local = HashMap::from([(rec.clone(), (Instant::now(), idx))]);
        prune_idle_map(&mut local, Instant::now() + IDLE_TTL + Duration::from_secs(1));
        assert!(local.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod cite_tests {
    #[test]
    fn a_citation_names_the_row_and_no_legacy_script() {
        let line = super::cite("c7cafe67-c90f-498f-b5ca-e78910fe221a");
        assert!(line.starts_with("reopen: row c7cafe67 of the owner's record"), "{line}");
        assert!(line.contains("fleet chat ack c7cafe67 done --sha S|--task T|--reply TEXT"), "{line}");
        for gone in ["ownerwords.py", "python3", "--state-root", "fleetd/hooks/"] {
            assert!(!line.contains(gone), "the citation names a legacy script reader ({gone:?}): {line}");
        }
    }
}
