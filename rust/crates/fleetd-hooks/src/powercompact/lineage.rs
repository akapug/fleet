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
//! The record is read through the one index the process holds of it (crate::facts::ownerwords).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::owners::{OwnerReader, OwnerWord, Taken};
use super::replies::Reply;
use crate::facts::ownerwords::{with_index, Row};

/// How many days of the owner's words to this seat a carry holds across its sessions.
pub(super) const DAYS_DEFAULT: i64 = 14;
/// The seats that also carry his words to the other agents.
const OTHERS_KEY: &str = "compaction.words_to_others";
const OTHERS_S: f64 = 2.0 * DAY_S;
const OTHERS_IDS_S: f64 = 7.0 * DAY_S;
/// The lane of what he says by voice: the voice hands it on, so it is no one agent's private message.
const VOICE: &str = "voice-front";
/// How a carry opens that lacks the seat's earlier sessions.
pub(super) const SHORT_MARK: &str = "CARRY SHORT:";
/// The `family` of a word that no program's transcript holds: it was heard by phone, and he typed it nowhere.
pub(super) const BY_PHONE: &str = "phone";
/// The setting's own maximum, and the oldest row of a session's own words.
const DAYS_MAX: i64 = 31;
const DAY_S: f64 = 86_400.0;

/// The time of a transcript's own stamp.
pub(super) fn stamp_epoch(stamp: &str) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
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

/// A row of the record as a carry's word; one he said by phone is of the family [`BY_PHONE`].
fn word(row: &Row) -> Option<OwnerWord> {
    let family = if row.by_phone() { BY_PHONE } else { "claude" };
    Some(OwnerWord { id: row.id.to_string(), ts: row.at.to_string(), is_correction: row.corrects, text: row.words()?.to_owned(), family: family.into(), reply: Reply::Unmarked })
}

/// Owner words recorded in `owner-words.jsonl` for `session` itself (newest first, non-withdrawn), for harnesses
/// without a `.jsonl` transcript (e.g. Devin) whose owner prompts are logged in the global owner-words record.
pub fn session_words(global_dir: &Path, settings: &BTreeMap<String, Value>, session: &str, now: f64) -> Vec<OwnerWord> {
    let session = session.trim();
    if session.is_empty() {
        return Vec::new();
    }
    let record = crate::settle::expand_dir(global_dir, settings, None, "quote_check.record_file", None);
    let since = now - DAYS_MAX as f64 * DAY_S;
    let mut taken = Taken::default();
    let mut words: Vec<OwnerWord> = with_index(record, |index| {
        index.refresh(settings);
        let index = index.earlier(false).unwrap_or(index);
        index.recorded().filter(|r| r.heard && r.session() == session && r.epoch.is_some_and(|at| at >= since)).filter_map(word).filter(|w| taken.take(w)).collect()
    });
    words.sort_by_cached_key(|w| std::cmp::Reverse(stamp_epoch(&w.ts).map_or(0, |t| (t * 1000.0) as i64)));
    words
}

/// `own` (this session's words, newest first) with what the owner said to `seat` in its other sessions over the last
/// 14 days. This session's own words are never dropped for their age.
pub fn across_sessions(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: Option<&str>, session: &str, own: Vec<OwnerWord>, now: f64, mark_replies: bool) -> Lineage {
    let days = DAYS_DEFAULT;
    // What the last publish of this session found: whose session it is where a call names no seat, and whether the record
    // held earlier words then.
    let last = fleetd_infra::fs::read_regular(&heard_path(global_dir, session)).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok()).unwrap_or(Value::Null); // fail-open-allow: no earlier publish says nothing about this one
    let last_text = |k: &str| last.get(k).and_then(Value::as_str).unwrap_or("");
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()).or(Some(last_text("seat"))).filter(|s| !s.is_empty() && days > 0) else {
        return Lineage { words: own, ..Lineage::default() };
    };
    let record = crate::settle::expand_dir(global_dir, settings, None, "quote_check.record_file", None);
    let (me, renamed) = (seat.to_lowercase(), fleetd_seats::record::current_names(global_dir));
    let names: Vec<&str> = std::iter::once(&*me).chain(renamed.iter().filter(|(_, now)| now.to_lowercase() == me).map(|(name, _)| &**name)).collect();
    let is_me = |name: &str| names.iter().any(|n| n.eq_ignore_ascii_case(name));
    let mut taken = Taken::default();
    for w in &own {
        taken.take(w);
    }
    let since = now - days as f64 * DAY_S;
    let to_others = settings.get(OTHERS_KEY).and_then(Value::as_array).is_some_and(|a| a.iter().filter_map(Value::as_str).any(is_me));
    let local = crate::localread::LocalRead::read(settings, &global_dir.join("fleetd-front"));
    let read = with_index(record.clone(), |index| {
        index.refresh(settings);
        let index = index.earlier(!last_text("oldest").is_empty())?;
        // Whose session it is, where a row names no seat: the seat every row of it that names one names.
        let mut mine_alone: HashMap<&str, bool> = HashMap::new();
        for (session, at) in index.every_recorded().filter_map(|r| Some((r.session(), r.said_at()?))).filter(|(s, _)| !s.is_empty()) {
            *mine_alone.entry(session).or_insert(true) &= is_me(at);
        }
        let mine = |r: &Row| r.said_at().map_or_else(|| mine_alone.get(r.session()) == Some(&true), is_me);
        let (mut older, mut oldest, mut heard) = (None::<&str>, None::<&str>, Vec::new());
        for row in index.recorded().filter(|r| r.heard && r.session() != session && mine(r)) {
            let Some(at) = row.epoch else { continue };
            if at < since {
                older = Some(older.map_or(&*row.at, |o| o.min(&row.at)));
            } else if let Some(w) = word(row) {
                oldest = Some(oldest.map_or(&*row.at, |o| o.min(&row.at)));
                if taken.take(&w) {
                    heard.push((row.session().to_owned(), w));
                }
            }
        }
        let (mut others, mut ids) = (Vec::new(), BTreeMap::<String, Vec<String>>::new());
        for row in index.recorded().filter(|r| to_others && r.heard && r.session() != session && !mine(r)) {
            let to = row.said_at();
            let Some(age) = row.epoch.map(|at| now - at).filter(|age| *age < OTHERS_IDS_S) else { continue };
            if (row.private() && to != Some(VOICE)) || local.keeps(to) { continue; }
            let to = to.unwrap_or("an agent the record does not name");
            let Some(mut w) = word(row).filter(|w| taken.take(w)) else { continue };
            if age < OTHERS_S {
                w.text = format!("[said to {to}, not to you] {}", w.text);
                others.push(w);
            } else {
                ids.entry(to.to_owned()).or_default().push(w.id.chars().take(8).collect());
            }
        }
        Ok((older.map(str::to_owned), oldest.unwrap_or("").to_owned(), heard, others, ids))
    });
    let (older, oldest, heard, mut others, ids): (Option<String>, String, Vec<(String, OwnerWord)>, Vec<OwnerWord>, BTreeMap<String, Vec<String>>) = match read {
        Ok(read) => read,
        Err(why) => return Lineage { words: own, short: Some(why), ..Lineage::default() },
    };
    let older = older.map_or_else(String::new, |at| format!("OLDER WORDS NOT HERE: of what the owner said to this seat in its other sessions this carry holds the last {days} days. What they said before, back to {at}, is verbatim in {} (each row names its seat or session).", record.display()));
    let ids: Vec<String> = ids.iter().map(|(to, ids)| format!("{to}: {}", ids.join(" "))).collect();
    let by_id = (!ids.is_empty()).then(|| format!("HIS WORDS TO OTHER AGENTS, two to seven days old, by id in {}: {}", record.display(), ids.join("; ")));
    let older = [older, by_id.unwrap_or_default()].into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
    let said_in: BTreeMap<String, String> = heard.iter().map(|(session, w)| (w.id.clone(), session.clone())).collect();
    let mut earlier: Vec<OwnerWord> = heard.into_iter().map(|(_, w)| w).collect();
    let count = earlier.len();
    let mut words = own;
    if count + others.len() > 0 {
        words.append(&mut earlier);
        words.append(&mut others);
        words.sort_by_cached_key(|w| std::cmp::Reverse(stamp_epoch(&w.ts).map_or(0, |t| (t * 1000.0) as i64)));
    }
    if mark_replies {
        answered_earlier(global_dir, &mut words, &said_in);
    }
    Lineage { words, earlier: count, oldest, older, short: None }
}

/// The reply states of the newest words an earlier session heard, from that session's own record ([`said_in`]: id to
/// session). One that record cannot give says so.
fn answered_earlier(global_dir: &Path, words: &mut [OwnerWord], said_in: &BTreeMap<String, String>) {
    let marked = super::replies::REPLY_MARKS_DEFAULT;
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
