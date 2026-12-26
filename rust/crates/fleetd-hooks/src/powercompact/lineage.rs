//! The owner's words a SEAT heard in the sessions before this one, from the owner-words record.
//!
//! THE CLASS IT CURES. A carry read the owner's words from the current session file alone, and a seat that starts a
//! new session (restart, relaunch, fold, account move) starts a new file.
//!
//! THE SOURCE is the one record quote-check reads ("quote_check.record_file"): a row names its session, and the live
//! writer's rows name the seat, so a session is the seat's when its rows name the seat (or a former name of it, by
//! the rename lineage) and no other. A row that names another seat is never this seat's, nor is a withdrawn or a private one.
//! A message he sent from his console was typed at no session: it is the seat's it was said `to`, a private one too (only
//! he and that seat read it, and the carry is that seat's).
//!
//! One index per record, held by the process and read past a byte cursor: the record is several MB and a publish runs at
//! every prompt.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::heap::Reading;
use serde_json::Value;

use super::owners::{is_correction, OwnerReader, OwnerWord, Taken};
use super::replies::Reply;
use crate::settle::owner_provenance::{opens_a_machine_envelope, paste_inner, poster_mark, upkeep_prompt};

/// How many days of the owner's words to this seat a carry holds across its sessions (0: this session's alone).
pub const DAYS_SETTING: &str = "compaction.carry_days";
const DAYS_DEFAULT: i64 = 14;
/// How a carry opens that lacks the seat's earlier sessions.
pub(super) const SHORT_MARK: &str = "CARRY SHORT:";
/// The setting's own maximum, and the oldest row the index keeps.
const DAYS_MAX: i64 = 31;
const DAY_S: f64 = 86_400.0;
/// Record paths one process holds an index for (tests open many estates).
const HELD_MAX: usize = 4;

struct Row {
    epoch: f64,
    session: String,
    seat: String,
    word: OwnerWord,
}

/// The time of a transcript's own stamp.
pub(super) fn stamp_epoch(stamp: &str) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
}

#[derive(Default)]
struct Index {
    file: (u64, u64),
    offset: u64,
    /// Both files have been read whole at least once: what is held stands in when a later read fails.
    ready: bool,
    rows: Vec<Row>,
    /// The first words of each (session, row's seat), kept past `rows`' age so a carry can say how far back they go.
    first: HashMap<(String, String), (f64, String, String)>,
    /// Each session's seats, casefolded, as its rows name them.
    seats: HashMap<String, BTreeSet<String>>,
    gone_at: Option<(u64, u64, i64, i64)>,
    gone: BTreeSet<String>,
}

static HELD: OnceLock<Mutex<Vec<(PathBuf, Index)>>> = OnceLock::new();

pub(super) fn census() -> Vec<Reading> {
    let base = Reading::new(
        "hooks.powercompact.lineage",
        "powercompact/lineage.rs:HELD",
        "HELD_MAX (4) owner-words records, each its rows of the last DAYS_MAX (31) days",
    )
    .bound(HELD_MAX);
    match HELD.get() {
        Some(m) => vec![base.read(m, |r, held| {
            let rows: usize = held.iter().flat_map(|(_, i)| &i.rows).map(|r| r.word.text.capacity() + r.word.id.capacity() + r.word.ts.capacity() + r.session.capacity() + r.seat.capacity() + 160).sum();
            let bytes = rows + held.iter().map(|(_, i)| i.first.len() * 200).sum::<usize>();
            r.entries(held.len()).bytes(bytes as u64)
        })],
        None => vec![base.entries(0).bytes(0)],
    }
}

/// The record still holds rows an older reader took for the owner's (a relaunch's first turn, a beacon's pasted line): the
/// carry's own readers refuse them, so a row is asked again.
fn machine(words: &str, settings: &BTreeMap<String, Value>) -> bool {
    let one = |w: &str| opens_a_machine_envelope(w) || poster_mark(w) || upkeep_prompt(w, settings);
    one(words) || paste_inner(words).is_some_and(one)
}

impl Index {
    /// Read what was appended since; a record replaced or cut shorter is read again from its head.
    /// `had`: an earlier publish of this session did find words in the record, so a record now gone is a loss.
    fn refresh(&mut self, record: &Path, settings: &BTreeMap<String, Value>, now: f64, had: bool) -> Result<(), String> {
        let why = |e: std::io::Error| format!("the owner-words record {} does not read ({e})", record.display());
        let mut fh = match fleetd_infra::fs::open_no_follow(record, fs::OpenOptions::new().read(true), false) {
            Ok(fh) => fh,
            // No record yet, a new estate: the owner has said nothing anywhere.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.offset == 0 && !had => return Ok(()),
            Err(e) => return Err(why(e)),
        };
        let meta = fh.metadata().map_err(why)?;
        if !meta.is_file() {
            return Err(format!("the owner-words record {} is no file", record.display()));
        }
        if self.file != (meta.dev(), meta.ino()) || meta.len() < self.offset {
            *self = Index { file: (meta.dev(), meta.ino()), ..Index::default() };
        }
        if meta.len() > self.offset {
            fh.seek(SeekFrom::Start(self.offset)).map_err(why)?;
            let mut data = Vec::new();
            fh.take(meta.len() - self.offset).read_to_end(&mut data).map_err(why)?;
            let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
            for line in data[..end].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                self.take(line, settings, now);
            }
            self.offset += end as u64;
        }
        self.rows.retain(|r| r.epoch >= now - DAYS_MAX as f64 * DAY_S);
        let sidecar = fleetd_infra::ownerwords::withdrawn_path(record);
        let at = fs::metadata(&sidecar).ok().map(|m| (m.ino(), m.len(), m.mtime(), m.mtime_nsec())); // fail-open-allow: an unread stamp only has the withdrawn ids read again
        if at != self.gone_at {
            self.gone = crate::facts::ownerwords::withdrawn_ids_read(record)?;
            self.gone_at = at;
        }
        self.ready = true;
        Ok(())
    }

    fn take(&mut self, line: &[u8], settings: &BTreeMap<String, Value>, now: f64) {
        let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(line) else { return };
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let to = fleetd_infra::ownerwords::sent_to(&row).unwrap_or("").to_lowercase();
        let (session, seat) = (text("session"), if to.is_empty() { text("seat").to_lowercase() } else { to.clone() });
        if session.is_empty() && to.is_empty() {
            return;
        }
        if !session.is_empty() && !seat.is_empty() {
            self.seats.entry(session.to_owned()).or_default().insert(seat.clone());
        }
        let Some(epoch) = stamp_epoch(text("at")) else { return };
        if text("text").trim().is_empty() || (to.is_empty() && fleetd_infra::ownerwords::private(&row)) || machine(text("text"), settings) {
            return;
        }
        let first = self.first.entry((session.to_owned(), seat.clone())).or_insert_with(|| (epoch, text("at").to_owned(), text("id").to_owned()));
        if epoch < first.0 {
            *first = (epoch, text("at").to_owned(), text("id").to_owned());
        }
        if epoch < now - DAYS_MAX as f64 * DAY_S {
            return;
        }
        let words = match fleetd_infra::ownerwords::attributed(&row) {
            Ok(his) => his.into_owned(),
            // Kept as context; `render::owner_entry` says it is not proven.
            Err(_) if text("id").starts_with(fleetd_infra::ownerwords::LISTED_ID) => text("text").to_owned(),
            Err(_) => return,
        };
        self.rows.push(Row {
            epoch,
            session: session.to_owned(),
            seat,
            word: OwnerWord { id: text("id").to_owned(), ts: text("at").to_owned(), is_correction: is_correction(&words), text: words, family: "claude".into(), reply: Reply::Unmarked },
        });
    }
}

/// What the seat's earlier sessions add to a carry.
#[derive(Debug, Default, PartialEq)]
pub struct Lineage {
    /// This session's words and the earlier sessions', newest first, each once.
    pub words: Vec<OwnerWord>,
    /// How many of them an earlier session heard.
    pub earlier: usize,
    /// The stamp of the oldest thing the owner said to the seat in another session inside the window, "" when none.
    pub oldest: String,
    /// What the window leaves out, said as the carry says it: how far back it goes and where it is whole. "" when nothing.
    pub older: String,
    /// Why the earlier sessions could not be read: the carry is this session's alone, and says so.
    pub short: Option<String>,
}

/// The seat's memory profile's days, else the setting's.
pub(super) fn carry_days(settings: &BTreeMap<String, Value>, global_dir: &Path, seat: Option<&str>) -> i64 {
    fleetd_seats::profiles::int(settings, None, global_dir, seat, DAYS_SETTING)
        .or_else(|| settings.get(DAYS_SETTING).or_else(|| crate::facts::catalog_default(DAYS_SETTING)).and_then(Value::as_i64))
        .unwrap_or(DAYS_DEFAULT)
        .clamp(0, DAYS_MAX)
}

fn take_index(record: &Path) -> (std::sync::MutexGuard<'static, Vec<(PathBuf, Index)>>, Index) {
    let mut held = HELD.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let index = match held.iter().position(|(p, _)| p == record) {
        Some(at) => held.remove(at).1,
        None => Index::default(),
    };
    (held, index)
}

fn return_index(mut held: std::sync::MutexGuard<'static, Vec<(PathBuf, Index)>>, record: PathBuf, index: Index) {
    while held.len() >= HELD_MAX {
        held.remove(0);
    }
    held.push((record, index));
}

/// Owner words recorded in `owner-words.jsonl` for `session` itself (newest first, non-withdrawn), for harnesses
/// without a `.jsonl` transcript (e.g. Devin) whose owner prompts are logged in the global owner-words record.
pub fn session_words(global_dir: &Path, settings: &BTreeMap<String, Value>, session: &str, now: f64) -> Vec<OwnerWord> {
    let session = session.trim();
    if session.is_empty() {
        return Vec::new();
    }
    let record = crate::settle::expand_dir(global_dir, settings, None, "quote_check.record_file", None);
    let (held, mut index) = take_index(&record);
    let _ = index.refresh(&record, settings, now, false);
    let mut taken = Taken::default();
    let mut words: Vec<OwnerWord> = index
        .rows
        .iter()
        .filter(|r| r.session == session && !index.gone.contains(&r.word.id) && taken.take(&r.word))
        .map(|r| r.word.clone())
        .collect();
    return_index(held, record, index);
    words.sort_by_cached_key(|w| std::cmp::Reverse(stamp_epoch(&w.ts).map_or(0, |t| (t * 1000.0) as i64)));
    words
}

/// `own` (this session's words, newest first) with what the owner said to `seat` in its other sessions over the last
/// `compaction.carry_days` days. This session's own words are never dropped for their age.
pub fn across_sessions(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: Option<&str>, session: &str, own: Vec<OwnerWord>, now: f64) -> Lineage {
    let days = carry_days(settings, global_dir, seat);
    // What the last publish of this session found: whose session it is where a call names no seat, and whether the record
    // held earlier words then.
    let last = fleetd_infra::fs::read_regular(&heard_path(global_dir, session)).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok()).unwrap_or(Value::Null); // fail-open-allow: no earlier publish says nothing about this one
    let last_text = |k: &str| last.get(k).and_then(Value::as_str).unwrap_or("");
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()).or(Some(last_text("seat"))).filter(|s| !s.is_empty() && days > 0) else {
        return Lineage { words: own, ..Lineage::default() };
    };
    let record = crate::settle::expand_dir(global_dir, settings, None, "quote_check.record_file", None);
    let (held, mut index) = take_index(&record);
    if let Err(why) = index.refresh(&record, settings, now, !last_text("oldest").is_empty()) {
        // What earlier sessions heard does not change, so an index read whole before still holds it.
        if !index.ready {
            return Lineage { words: own, short: Some(why), ..Lineage::default() };
        }
    }
    let (me, renamed) = (seat.to_lowercase(), fleetd_seats::record::current_names(global_dir));
    let is_me = |name: &str| name == me || renamed.get(name).is_some_and(|now| now.to_lowercase() == me);
    let mut taken = Taken::default();
    for w in &own {
        taken.take(w);
    }
    let since = now - days as f64 * DAY_S;
    let mine = |session: &str, seat: &str| if seat.is_empty() { index.seats.get(session).is_some_and(|s| s.iter().all(|n| is_me(n))) } else { is_me(seat) };
    let heard: Vec<&Row> = index.rows.iter().filter(|r| r.session != session && r.epoch >= since && !index.gone.contains(&r.word.id) && mine(&r.session, &r.seat)).collect();
    let older = index
        .first
        .iter()
        .filter(|((s, by), (epoch, _, id))| s != session && *epoch < since && !index.gone.contains(id) && mine(s, by))
        .map(|(_, (_, at, _))| at.as_str())
        .min()
        .map_or_else(String::new, |at| format!("OLDER WORDS NOT HERE: of what the owner said to this seat in its other sessions this carry holds the last {days} days (compaction.carry_days). What they said before, back to {at}, is verbatim in {} (each row names its seat or session).", record.display()));
    let oldest = heard.iter().map(|r| r.word.ts.as_str()).min().unwrap_or("").to_owned();
    let heard: Vec<&Row> = heard.into_iter().filter(|r| taken.take(&r.word)).collect();
    let said_in: BTreeMap<String, String> = heard.iter().map(|r| (r.word.id.clone(), r.session.clone())).collect();
    let mut earlier: Vec<OwnerWord> = heard.into_iter().map(|r| r.word.clone()).collect();
    return_index(held, record, index);
    let count = earlier.len();
    let mut words = own;
    if count > 0 {
        words.append(&mut earlier);
        words.sort_by_cached_key(|w| std::cmp::Reverse(stamp_epoch(&w.ts).map_or(0, |t| (t * 1000.0) as i64)));
    }
    answered_earlier(global_dir, settings, &mut words, &said_in);
    Lineage { words, earlier: count, oldest, older, short: None }
}

/// The reply states of the newest words an earlier session heard, from that session's own record ([`said_in`]: id to
/// session). One that record cannot give says so.
fn answered_earlier(global_dir: &Path, settings: &BTreeMap<String, Value>, words: &mut [OwnerWord], said_in: &BTreeMap<String, String>) {
    let marked = settings
        .get(super::replies::MARKS_SETTING)
        .or_else(|| crate::facts::catalog_default(super::replies::MARKS_SETTING))
        .and_then(Value::as_i64)
        .map_or(64, |n| n.max(0) as usize);
    let reader = OwnerReader::new(global_dir);
    let mut read: BTreeMap<&str, BTreeMap<String, Reply>> = BTreeMap::new();
    for word in words.iter_mut().take(marked) {
        let Some(session) = said_in.get(&word.id).filter(|s| !s.is_empty()) else { continue };
        let states = read.entry(session).or_insert_with(|| super::owners::states_of(global_dir, session, &reader));
        let unread = || Reply::Unread { why: "its earlier session's transcript does not give it".into() };
        word.reply = states.get(&word.id).filter(|r| **r != Reply::Unmarked).cloned().unwrap_or_else(unread);
    }
}

/// `<store>/<session>.heard.json`: [`note_heard`]'s file.
fn heard_path(global_dir: &Path, session: &str) -> PathBuf {
    super::store_dir(global_dir).join(format!("{}.heard.json", super::safe_name(session)))
}

/// Note in `<store>/<session>.heard.json` how far back this session's carry must reach, for the stack's memory layer
/// (fleetd-bones `stack_pass::needs`), which holds it against what the plugin's record says the compaction placed.
pub fn note_heard(global_dir: &Path, session: &str, seat: Option<&str>, heard: &Lineage) {
    let doc = serde_json::json!({"v": 1, "session": session, "seat": seat, "oldest": heard.oldest, "short": heard.short});
    super::write_text(&heard_path(global_dir, session), &format!("{doc}\n"));
}
