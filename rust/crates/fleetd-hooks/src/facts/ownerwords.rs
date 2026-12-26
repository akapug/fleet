
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::regex::{python as py_regex, Regex};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::{catalog_default, is_py_space, LiveFactContext, LiveReader};
use crate::settle::owner_provenance::Ledgers;
use fleetd_chat::askedbefore::Whose;

pub(crate) static READERS: &[(&str, LiveReader)] = &[("ownerwords.find", read_find), ("ownerwords.nearest", read_nearest), ("ownerwords.asked", read_asked), ("ownerwords.names", read_names)];

const K_CONTEXT: &str = "quote_check.context_chars";
const K_MISS_MB: &str = "quote_check.miss_scan_mb";
const K_SUBJECT: &str = "quote_check.subject_words";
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
use fleetd_infra::ownerwords::{STOP, excerpt, lower_in_place, strip_pasted, Span, WordIndex};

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

/// Compact storage of a row's own text: when `his_own(text)` matches `flat` verbatim (the common case for
/// prompts without pasted or quoted blocks), avoid storing a second heap copy of the text.
enum OwnText {
    None,
    SameAsFlat,
    Distinct(Box<str>),
}

impl fleetd_infra::heap::HeapSize for OwnText {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Distinct(s) => s.len(),
            Self::None | Self::SameAsFlat => 0,
        }
    }
}

/// Compact storage of `lower_in_place(body())`: when `body()` is already lowercase, reuse it without a copy.
enum LowText {
    SameAsBody,
    Distinct(Box<str>),
}

impl fleetd_infra::heap::HeapSize for LowText {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Distinct(s) => s.len(),
            Self::SameAsBody => 0,
        }
    }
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

impl fleetd_infra::heap::HeapSize for SeenIds {
    fn heap_bytes(&self) -> usize {
        self.0.len().saturating_mul(std::mem::size_of::<u32>())
    }
}

/// Process-local content-word interner for one `Index`, replacing per-row `BTreeSet<String>` and `String`-keyed `df`.
#[derive(Default)]
struct WordVocab {
    ids: HashMap<Box<str>, u32>,
}

impl WordVocab {
    fn intern(&mut self, word: &str) -> u32 {
        if let Some(&id) = self.ids.get(word) {
            return id;
        }
        let id = u32::try_from(self.ids.len()).unwrap_or(u32::MAX);
        self.ids.insert(word.into(), id);
        id
    }

    fn get(&self, word: &str) -> Option<u32> {
        self.ids.get(word).copied()
    }

    fn len(&self) -> usize {
        self.ids.len()
    }
}

fleetd_infra::heap_size!(WordVocab; ids);

struct Row {
    id: Box<str>,
    at: Box<str>,
    seat: Option<Box<str>>,
    session: Option<Box<str>>,
    /// The seat he sent it to from his console (`fleetd_infra::ownerwords::sent_to`).
    to: Option<Box<str>>,
    /// Who typed it, as the record names them, and his own words in it: pasted and quoted text left out.
    speakers: Vec<String>,
    own: OwnText,
    /// The whole prompt folded: what names it (`twin_key`), never what a lookup reads as his.
    flat: Box<str>,
    /// `body()` lowered: what he pasted is another's text, so no quote is found in it.
    low: LowText,
    /// Folded text with `<pasted_content ...>...</pasted_content>` removed when present; `None` matches `flat`.
    body_no_paste: Option<Box<str>>,
    /// The interned content words of `own`, sorted unique, which the nearest record is looked for by.
    seen: SeenIds,
    /// A DM he typed in the console (fleetd_infra::ownerwords::private): the seat that has it may quote it, no other is shown it.
    private: bool,
    /// A trusted source gives the words to a person (`fleetd_infra::ownerwords::attributed`); without one they are no order.
    proven: bool,
}

impl Row {
    /// `width` characters of his words around `at`, or that they are private.
    fn shown(&self, at: usize, width: usize) -> String {
        if self.private { "(a private message, not shown)".to_string() } else { excerpt(self.body(), at, width) }
    }

    fn body(&self) -> &str {
        self.body_no_paste.as_deref().unwrap_or(&self.flat)
    }

    fn low(&self) -> &str {
        match &self.low {
            LowText::SameAsBody => self.body(),
            LowText::Distinct(s) => s,
        }
    }

    fn own(&self) -> Option<&str> {
        match &self.own {
            OwnText::None => None,
            OwnText::SameAsFlat => Some(&self.flat),
            OwnText::Distinct(s) => Some(s),
        }
    }
}

/// The ids a withdrawal stands on now, beside `record` (crate::secondtime reads none of them back to a model).
pub(crate) fn withdrawn_ids(record: &std::path::Path) -> std::collections::BTreeSet<String> {
    let mut gone = Withdrawals::new(withdrawn_path(record));
    gone.refresh();
    gone.ids.iter().cloned().collect()
}

/// [`withdrawn_ids`] of a sidecar that read whole, else why it did not: a caller that hands the owner's words to a model
/// must not take "none withdrawn" from a file it could not read.
pub(crate) fn withdrawn_ids_read(record: &std::path::Path) -> Result<std::collections::BTreeSet<String>, String> {
    let mut gone = Withdrawals::new(withdrawn_path(record));
    gone.refresh();
    match gone.why {
        Some(why) => Err(why),
        None => Ok(gone.ids.into_iter().collect()),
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

struct Index {
    path: PathBuf,
    ino: Option<(u64, u64)>,
    offset: u64,
    head: Vec<u8>,
    every: Vec<Row>,
    /// `every` less the withdrawn rows, by position: the rows a lookup reads.
    rows: Vec<usize>,
    /// Which of `every` hold a word, by position.
    held: WordIndex,
    ids: HashSet<Box<str>>,
    vocab: WordVocab,
    /// Document frequency per interned word id (`df[word_id as usize]`).
    df: Vec<u32>,
    why: Option<String>,
    corrupt: bool,
    active: HashMap<PathBuf, Active>,
    gone: Withdrawals,
    gone_seen: Option<u64>,
}

impl Index {
    fn new(path: PathBuf) -> Self {
        let gone = Withdrawals::new(withdrawn_path(&path));
        Index {
            path,
            ino: None,
            offset: 0,
            head: Vec::new(),
            every: Vec::new(),
            rows: Vec::new(),
            held: WordIndex::default(),
            ids: HashSet::new(),
            vocab: WordVocab::default(),
            df: Vec::new(),
            why: None,
            corrupt: false,
            active: HashMap::new(),
            gone,
            gone_seen: None,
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

    fn refresh(&mut self) {
        self.read();
        self.withdraw();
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
            for (n, row) in self.every.iter().enumerate() {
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
        if self.why.is_none() {
            self.why = self.gone.why.clone();
        }
    }

    fn read(&mut self) {
        let mut file = match open_no_follow(&self.path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.restart();
                self.why = Some(format!("no record yet at {}", self.path.display()));
                return;
            }
            Err(e) => {
                self.why = Some(format!("the record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                return;
            }
        };
        let meta = match file.metadata() {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                self.why = Some("the record did not read (IsADirectoryError)".to_string());
                return;
            }
            Err(e) => {
                self.why = Some(format!("the record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                return;
            }
        };
        let key = (meta.dev(), meta.ino());
        if self.ino != Some(key) || meta.len() < self.offset {
            self.restart();
            self.ino = Some(key);
        }
        if meta.len() == self.offset {
            self.why = self.corrupt.then(|| "corrupt owner record".to_string());
            return;
        }
        if !self.head.is_empty() {
            // Replaced under the same inode: read it again whole.
            match read_at(&mut file, 0, self.head.len() as u64) {
                Ok(probe) if probe == self.head => {}
                Ok(_) => {
                    self.restart();
                    self.ino = Some(key);
                }
                Err(e) => {
                    self.why = Some(format!("the record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                    return;
                }
            }
        }
        let data = match read_at(&mut file, self.offset, meta.len() - self.offset) {
            Ok(d) => d,
            Err(e) => {
                self.why = Some(format!("the record did not read ({})", fleetd_infra::unit_census::io_class(&e)));
                return;
            }
        };
        let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1); // a torn tail waits for its newline
        let cold = self.offset == 0;
        if cold {
            self.head = data[..end.min(64)].to_vec();
        }
        for (_, raw) in lines(&data, end).filter(|(_, l)| !l.is_empty()) {
            let added = match serde_json::from_slice::<Value>(raw) {
                Ok(Value::Object(row)) => self.add(&row),
                _ => false,
            };
            self.corrupt |= !added;
        }
        if cold {
            self.every.shrink_to_fit();
            self.rows.shrink_to_fit();
            self.df.shrink_to_fit();
        }
        self.offset += end as u64;
        self.why = if self.corrupt {
            Some("corrupt owner record".to_string())
        } else if end < data.len() {
            Some("incomplete owner record".to_string())
        } else {
            None
        };
    }

    fn add(&mut self, row: &Map<String, Value>) -> bool {
        let (Some(id), Some(text)) = (row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()), row.get("text").and_then(Value::as_str))
        else {
            return false;
        };
        if !self.ids.insert(id.into()) {
            return true;
        }
        let given = fleetd_infra::ownerwords::attributed(row);
        let proven = given.is_ok();
        // Only what he typed of it is read as his; a prompt that is not his is held whole, and named for what it is.
        let text = given.as_deref().unwrap_or(text);
        let flat = fold(text);
        let body_no_paste = text.contains("<pasted_content").then(|| fold(&strip_pasted(text)));
        let body = body_no_paste.as_deref().unwrap_or(&flat);
        let low_str = lower_in_place(body);
        self.held.add(self.every.len() as u32, &low_str);
        let low = if low_str == body { LowText::SameAsBody } else { LowText::Distinct(low_str.into_boxed_str()) };
        let own_opt = fleetd_chat::askedbefore::his_own(text);
        let mut seen_ids: Vec<u32> = words(own_opt.as_deref().unwrap_or(""))
            .into_iter()
            .map(|w| self.vocab.intern(&w))
            .collect();
        seen_ids.sort_unstable();
        seen_ids.dedup();
        let seen = SeenIds(seen_ids.into_boxed_slice());
        let own = match own_opt {
            None => OwnText::None,
            Some(ref s) if s == &flat => OwnText::SameAsFlat,
            Some(s) => OwnText::Distinct(s.into_boxed_str()),
        };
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
        let mut speakers = fleetd_chat::askedbefore::speakers(row);
        speakers.shrink_to_fit();
        self.every.push(Row {
            id: id.into(),
            at,
            seat,
            session,
            to,
            speakers,
            own,
            flat: flat.into_boxed_str(),
            low,
            body_no_paste: body_no_paste.map(String::into_boxed_str),
            seen,
            private: fleetd_infra::ownerwords::private(row),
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
        self.refresh();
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
                    self.add(&row);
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
        let at = |n: usize| {
            let row = &self.every[n];
            let low = row.low();
            let at = span.within(low).filter(|_| !self.gone.ids.contains(row.id.as_ref()) && keep(row))?;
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
                let low = own_low(row);
                got += pairs.iter().filter(|(pair, _)| low.contains(pair.as_str())).map(|(_, s)| s).sum::<f64>();
            }
            // The proof is asked of a row that would be shown, never of the whole record.
            if got >= score && got > 0.0 && whose.doubt(&row.speakers, row.own()).is_none() {
                (best, score) = (Some(row), got); // rows run oldest first, so a tie goes to the newer record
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

fleetd_infra::heap_size!(Row; id, at, seat, session, to, speakers, own, flat, low, body_no_paste, seen);
fleetd_infra::heap_size!(Withdrawals; path, ids, why);
fleetd_infra::heap_size!(Index; path, head, every, rows, held, ids, vocab, df, why, active, gone);

/// His own words in a row, lowered one character for one.
fn own_low(row: &Row) -> String {
    lower_in_place(row.own().unwrap_or(""))
}

static INDEX_HELD: OnceLock<Mutex<HashMap<PathBuf, Index>>> = OnceLock::new();

fn with_index<R>(path: PathBuf, f: impl FnOnce(&mut Index) -> R) -> R {
    let mut held = INDEX_HELD.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if !held.contains_key(&path) && held.len() >= HELD_MAX {
        held.clear();
    }
    f(held.entry(path.clone()).or_insert_with(|| Index::new(path)))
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

fn setting_int(ctx: &LiveFactContext, key: &str, default: i64) -> i64 {
    setting(ctx, key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(default)
}

fn record_path(ctx: &LiveFactContext) -> PathBuf {
    fleetd_infra::ownerwords::record_path(&ctx.global_dir, ctx.settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), None)
}

const MAX_MISS_MB: i64 = 256;

fn miss_cap_bytes(mb: i64) -> u64 {
    (mb.clamp(1, MAX_MISS_MB) as u64) << 20
}

fn miss_cap(ctx: &LiveFactContext) -> u64 {
    miss_cap_bytes(setting_int(ctx, K_MISS_MB, 8))
}

fn read_find(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let span = args.get(0).and_then(Value::as_str).ok_or("ownerwords.find wants [span, transcript]")?;
    let transcript = args.get(1).and_then(Value::as_str);
    let width = setting_int(ctx, K_CONTEXT, 300).max(0) as usize;
    let reader = Ledgers::new(&ctx.global_dir, &ctx.settings);
    let whose = Whose::of(&ctx.global_dir);
    // The words stand in his own prompt before another's, however new that one is.
    let look = |idx: &Index| -> Option<Value> {
        let his = |row: &Row| whose.doubt(&row.speakers, row.own()).is_none();
        // A row that holds the span but is not proven his is ANSWERED as what it is, never read past for another row: the
        // question is whether these words are presented as his, and a row of another's standing in the record is the
        // answer to it. Only a row no one holds is a miss, and a miss is `{hit: null, why: null}`, never the reading of a
        // row that could not be read.
        let (row, at) = idx.find_where(span, &his).or_else(|| idx.find(span))?;
        let doubt = whose.doubt(&row.speakers, row.own());
        let excerpt = if doubt.is_none() { row.shown(at, width) } else { String::new() };
        Some(json!({"id": row.id, "at": row.at, "excerpt": excerpt, "cite": cite(&row.id), "doubt": doubt,
                    "his": his(row), "unnamed": row.speakers.is_empty()}))
    };
    Ok(with_index(record_path(ctx), |idx| {
        idx.refresh();
        let mut hit = if idx.rows.is_empty() { None } else { look(idx) };
        if hit.is_none() || idx.why.is_some() {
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

fn ignore_words(ctx: &LiveFactContext) -> HashSet<String> {
    let mut ignore = HashSet::from(["per".to_string()]);
    for word in setting(ctx, K_SUBJECT).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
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
                    let low = own_low(row);
                    let at = shared.iter().find_map(|w| low.find(w.as_str())).map_or(0, |b| low[..b].chars().count());
                    let short: String = row.id.chars().take(8).collect();
                    let names: Vec<&str> = shared.iter().take(4).map(String::as_str).collect();
                    format!(
                        " Nearest record of his (shares {}): record {short} ({}): \"{}\"",
                        names.join(", "),
                        when(&row.at),
                        excerpt(row.own().unwrap_or(""), at, width)
                    )
                }
            }
        };
        json!({"clause": clause, "why": null})
    }))
}


const K_DIR_ENABLED: &str = "owner_directives.enabled";
const K_DIR_SHOWN: &str = "owner_directives.max_shown";
const K_DIR_QUOTE: &str = "owner_directives.quote_chars";
const K_DIR_CHARS: &str = "owner_directives.inject_chars";
const K_DIR_MIN: &str = "owner_directives.min_chars";
const K_DIR_AGE: &str = "owner_directives.max_age_h";
const K_DIR_ASK: &str = "owner_directives.ask_pattern";
const K_DIR_NARROW: &str = "owner_directives.narrow_words";
const K_DIR_BROAD: &str = "owner_directives.broad_words";
const K_SHELL_ACTS: &str = "quote_check.shell_acts";
const K_SPAWN_TOOLS: &str = "quote_check.spawn_tools";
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
    fn typed_here(&self, row: &Row, seat: Option<&str>, session: Option<&str>) -> bool {
        if let Some(to) = &row.to {
            return seat.is_some_and(|seat| to.eq_ignore_ascii_case(seat));
        }
        let owner = row.seat.as_deref().or_else(|| row.session.as_deref().and_then(|s| self.sessions.get(s).map(String::as_str)));
        (seat.is_some() && owner == seat) || (owner.is_none() && session.is_some() && row.session.as_deref() == session)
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

fleetd_infra::heap_size!(RelayRec; source_id, recipient, by, at, row_id);
fleetd_infra::heap_size!(DirectivesActs; path, sessions, slugs, closed, relays);

static ACTS_HELD: OnceLock<Mutex<HashMap<PathBuf, DirectivesActs>>> = OnceLock::new();

fn with_acts<R>(path: PathBuf, f: impl FnOnce(&mut DirectivesActs) -> R) -> R {
    let mut held = ACTS_HELD.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if !held.contains_key(&path) && held.len() >= HELD_MAX {
        held.clear();
    }
    f(held.entry(path.clone()).or_insert_with(|| DirectivesActs::new(path)))
}

/// Non-blocking heap census readings of `facts/ownerwords.rs` (`INDEX_HELD` and `ACTS_HELD`).
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let idx_base = Reading::new("hooks.ownerwords.index", "facts/ownerwords.rs:INDEX_HELD", "HELD_MAX")
        .bound(HELD_MAX);
    let idx = match INDEX_HELD.get() {
        Some(m) => idx_base.read(m, |r, held| r.of(held.len(), held)),
        None => idx_base.entries(0).bytes(0),
    };
    let acts_base = Reading::new("hooks.ownerwords.acts", "facts/ownerwords.rs:ACTS_HELD", "HELD_MAX")
        .bound(HELD_MAX);
    let acts = match ACTS_HELD.get() {
        Some(m) => acts_base.read(m, |r, held| r.of(held.len(), held)),
        None => acts_base.entries(0).bytes(0),
    };
    vec![idx, acts]
}

struct OpenDirective {
    id: String,
    at: f64,
    words: String,
    slug: String,
    relay: Option<Relay>,
}

/// Who relayed an owner's words to this seat, from which of his records, on which chat row.
struct Relay {
    by: String,
    source_id: String,
    row_id: String,
    at: String,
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
    let horizon = s_int(&ctx.settings, K_DIR_AGE, 24).max(1) as f64 * 3600.0;
    let record = record_path(ctx);
    let sidecar = acts_path(&record);
    with_index(record, |idx| {
        idx.refresh();
        with_acts(sidecar, |acts| {
            acts.refresh();
            idx.rows.iter().map(|&pos| &idx.every[pos])
                .filter(|row| row.proven && !row.body().trim().is_empty() && acts.typed_here(row, Some(seat), ctx.session_id()))
                .filter_map(|row| Some((row, UtcTimestamp::parse_iso_utc(&row.at)?.as_unix_f64())))
                .filter(|(_, at)| (-300.0..=horizon).contains(&(ctx.now_epoch - at)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(row, at)| (take_chars(&row.id, SHOWN_ID), at, row.body().to_string()))
        })
    })
}

fn open_directives(
    settings: &BTreeMap<String, Value>,
    rec_path: PathBuf,
    now: f64,
    seat: Option<&str>,
    session: Option<&str>,
) -> (Vec<OpenDirective>, bool) {
    let horizon = s_int(settings, K_DIR_AGE, 24).max(1) as f64 * 3600.0;
    let min_chars = s_int(settings, K_DIR_MIN, 60).max(0) as usize;
    let max_shown = s_int(settings, K_DIR_SHOWN, 3).max(0) as usize;
    let ask_pat = s_get(settings, K_DIR_ASK).and_then(Value::as_str).unwrap_or("");
    let ask_re = py_regex(ask_pat).ok();
    let sidecar = acts_path(&rec_path);

    with_index(rec_path, |idx| {
        idx.refresh();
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
            let twin = |row: &Row| fleetd_infra::ownerwords::twin_key(&row.at, &row.flat);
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
                if !row.proven || !acts.typed_here(row, seat, session) || acts.closed.contains(row.id.as_ref()) {
                    continue;
                }
                if let Some(key) = twin(row) {
                    if closed_twins.contains(&key) || !shown_twins.insert(key) {
                        continue;
                    }
                }
                let words = row.body();
                if ask_re.as_ref().is_some_and(|re| asks(words, min_chars, re)) {
                    let slug = acts
                        .slugs
                        .get(row.id.as_ref())
                        .cloned()
                        .unwrap_or_else(|| take_chars(&row.id, 6));
                    found.push(OpenDirective {
                        id: row.id.to_string(),
                        at,
                        words: words.to_string(),
                        slug,
                        relay: None,
                    });
                }
            }
            if let Some(seat_name) = seat {
                for (rid, rec) in &acts.relays {
                    if rec.recipient != seat_name || acts.closed.contains(rid) {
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
                        words: words.to_string(),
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
    directives_text(&ctx.settings, record_path(ctx), ctx.now_epoch, seat, ctx.session_id())
}

/// The ids of every directive of his that is still open, whichever seat holds it and however old: an ask by the directives'
/// own pattern that no act closed (crate::secondtime asks whether a repeat is one of them), in a row a trusted source gives
/// to him (`fleetd_infra::ownerwords::attributed`), as the readers beside it ask.
pub(crate) fn open_directive_ids(settings: &BTreeMap<String, Value>, record: &std::path::Path) -> std::collections::BTreeSet<String> {
    let min_chars = s_int(settings, K_DIR_MIN, 60).max(0) as usize;
    let pattern = s_get(settings, K_DIR_ASK).or_else(|| crate::facts::catalog_default(K_DIR_ASK)).and_then(Value::as_str).unwrap_or("");
    let Ok(re) = py_regex(pattern) else { return Default::default() };
    with_index(record.to_path_buf(), |idx| {
        idx.refresh();
        with_acts(acts_path(record), |acts| {
            acts.refresh();
            idx.rows.iter().map(|&pos| &idx.every[pos]).filter(|row| row.proven && !acts.closed.contains(row.id.as_ref()) && asks(row.body(), min_chars, &re))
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
    let (open, _) = open_directives(&settings, rec, now, Some(recipient), None);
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
    open_directives(&settings, rec, now, seat, session).0.into_iter().map(|d| (d.slug, d.id, d.at, d.words)).collect()
}

fn directives_text(
    settings: &BTreeMap<String, Value>,
    rec_path: PathBuf,
    now: f64,
    seat: Option<&str>,
    session: Option<&str>,
) -> Value {
    let (shown, bind_needed) = open_directives(settings, rec_path, now, seat, session);
    if shown.is_empty() {
        return json!({ "text": "", "ids": [], "bind": bind_needed });
    }
    let cap = s_int(settings, K_DIR_CHARS, 1000).max(0) as usize;
    let quote_chars = s_int(settings, K_DIR_QUOTE, 200).max(40) as usize;
    let broad: Vec<String> = s_get(settings, K_DIR_BROAD)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let head = format!(
        "{DIR_TAG} Open directives, his words, newest first; your passive headline names each [slug] with its state. Close with evidence: fleet store get hook:owner-directives."
    );
    let mut lines = vec![head];
    let mut used = lines[0].chars().count();
    let mut ids = Vec::new();
    for d in &shown {
        let hit = find_phrase(&d.words, &broad, false);
        let ex = directive_quote(&d.words, quote_chars, hit);
        let age = crate::settle::ownerask::oa_age(now - d.at);
        let line = match &d.relay {
            Some(relay) => format!(
                "- [{}] {} [RELAYED by {} from {}], {} ago: \"{}\" closed by: nothing yet",
                d.slug,
                take_chars(&d.id, 10),
                relay.by,
                take_chars(&relay.source_id, 8),
                age,
                ex
            ),
            None => format!(
                "- [{}] {}, {} ago: \"{}\" closed by: nothing yet",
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
        let acts = setting_words(ctx, K_SHELL_ACTS);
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
    let spawn_tools = setting_words(ctx, K_SPAWN_TOOLS);
    if spawn_tools.iter().any(|t| t == tool) {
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
    let narrow_words = setting_words(ctx, K_DIR_NARROW);
    let Some(narrow_at) = find_phrase(&folded, &narrow_words, true) else { return Value::Null };
    let broad_words = setting_words(ctx, K_DIR_BROAD);
    let session = ctx.session_id();
    let (shown, _) = open_directives(&ctx.settings, record_path(ctx), ctx.now_epoch, seat, session);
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
            assert!(idx.add(&row(id, "general", text)));
        }
        assert!(idx.add(&row("aaaaaaaa", "dm-seat-a", "never tell: the quetzal ledger stays closed")));
        let (hit, at) = idx.find("quetzal ledger stays closed").expect("the seat that has the message may quote it");
        let told = hit.shown(at, 300);
        assert!(told.contains("private message") && !told.contains("never") && !told.contains("quetzal"), "{told}");
        assert!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).is_none(), "another seat was shown a private message");
        assert!(idx.add(&row("bbbbbbbb", "general", "open the quetzal ledger")));
        assert_eq!(idx.nearest("which quetzal ledger", &HashSet::new(), &whose).unwrap().0.shown(0, 300), "open the quetzal ledger");
    }

    // danger: login: words sent to one seat, or from a device he never listed, would stand as typed at another
    #[test]
    fn a_console_message_is_typed_here_at_the_seat_he_sent_it_to_alone() {
        let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
        for (id, device, to) in [("dm", "listed", Some("Seat-A")), ("login", "login", Some("seat-a")), ("room", "listed", None)] {
            assert!(idx.add(json!({"id": id, "at": "2026-12-24T20:00:00Z", "seat": null, "session": null, "to": to, "speaker_by": "console", "device": device,
                "place": {"room": "x", "record": id}, "text": "water the beds"}).as_object().unwrap()));
        }
        let acts = DirectivesActs::new(PathBuf::from("/nonexistent/acts.jsonl"));
        let here = |seat: &str| -> Vec<&str> { idx.every.iter().filter(|r| acts.typed_here(r, Some(seat), Some("s-1"))).map(|r| r.id.as_ref()).collect() };
        assert_eq!((here("seat-a"), here("seat-b")), (vec!["dm"], vec![]));
    }

    #[test]
    fn a_quote_is_looked_up_at_the_same_cost_however_long_the_record_is() {
        let held = |rows: usize| {
            let mut idx = Index::new(PathBuf::from("/nonexistent/owner-words.jsonl"));
            for n in 0..rows {
                let row = json!({"id": format!("id{n}"), "at": "2026-12-22T00:00:00Z", "text": format!("prompt {n}: water bed number{n} at noon and leave the shed open")});
                assert!(idx.add(row.as_object().unwrap()));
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
                "seat": "fleet-demodc",
                "session": "sess-main",
                "speaker": "default",
                "speaker_by": "console",
                "place": {"room": "general", "record": format!("row-{n:05}")},
                "text": text,
            });
            assert!(idx.add(row.as_object().unwrap()));
        }
        idx.every.shrink_to_fit();
        idx.rows.shrink_to_fit();
        idx.df.shrink_to_fit();
        let heap = idx.heap_bytes();
        // Before interning Row.seen / deduplicating own & low, 3,000 rows (~550 KiB text) took ~8.8 MiB (>15x raw text).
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
