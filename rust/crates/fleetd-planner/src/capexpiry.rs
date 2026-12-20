//! The cap word expiry notice: a time-bounded capacity word (`subagent_cap.by_family` or `subagent_cap.family_lanes` with `valid_until`) never ends silently.
//!
//! THE PASS (`pass`, run by the capacity probe's clock body, probe.rs `Pass`, every `capacity.probe_interval_s`): each word
//! carrying a `valid_until` is told to its owners twice, once when its day ends within `capacity.expiry_notice_lead_s`
//! (PRE) and once when it has ended (EXPIRED). A word first seen already ended is told EXPIRED alone. Owners: a word naming
//! a register seat goes to that seat and to the lead its record names; a family budget goes to its split seats and their
//! leads; any other word (a family, a provider, the pool) goes to the escalation lead, else to the owner's phone.
//!
//! Each (kind, name, valid_until, phase) is told once: `capacity.expiry_notice_state_file` records it once a tell took
//! it, and each tell carries that same key, so a retry after a lost record writes no second row (its words are fixed for
//! the key). A record whose word left the settings is dropped.
//!
//! FAIL CLOSED: settings that do not read, an owner zone that did not load (a UTC day would end hours early), an unreadable
//! seat register, an invalid state bound, or a state file that does not read tell nothing and say UNKNOWN; a word is never
//! said expired on a reading that did not read. Partial recipient delivery records only the recipients that took it and
//! retries the rest on the next pass.
//!
//! THE BOARD (`expired_word`): a seat whose own word, family word or family budget ended reads `cap_expired`
//! ("word expired <day> (<word>)") beside the cap it fell to.

use crate::burnreset::Doors;
use crate::capacity::Inputs;
use crate::words::State;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const LEAD_KEY: &str = "capacity.expiry_notice_lead_s";
pub const STATE_KEY: &str = "capacity.expiry_notice_state_file";
pub const STATE_MAX_KEY: &str = "capacity.expiry_notice_state_max_bytes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Pre,
    Expired,
}

impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Phase::Pre => "pre",
            Phase::Expired => "expired",
        }
    }
}

/// Which setting a word lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `subagent_cap.by_family`.
    Word,
    /// `subagent_cap.family_lanes`.
    Budget,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Word => "word",
            Kind::Budget => "lanes",
        }
    }
}

/// One word owed a notice now.
#[derive(Clone, Debug, PartialEq)]
pub struct Due {
    pub kind: Kind,
    pub name: String,
    pub word: String,
    pub day: String,
    /// The instant its owner-zone day ends.
    pub end: f64,
    pub phase: Phase,
    /// A budget's split seats (empty for a cap word).
    pub split: Vec<String>,
}

impl Due {
    /// The once-key: the state file's record and the tell's operation key.
    pub fn key(&self) -> String {
        format!("{}:{}:{}:{}", self.kind.word(), self.name, self.day, self.phase.word())
    }
}

/// The phase a word with day end `end` is in at `now`: EXPIRED once ended, PRE within `lead_s` of it, else none.
pub fn phase(end: f64, now: f64, lead_s: f64) -> Option<Phase> {
    if now >= end {
        Some(Phase::Expired)
    } else if now >= end - lead_s {
        Some(Phase::Pre)
    } else {
        None
    }
}

/// Every word with a `valid_until` whose day ends, or has ended, at `inputs`' clock: the words owed a notice now. The
/// second is every (kind, name, day) carrying a `valid_until` at all, the records a state file keeps.
pub fn due(inputs: &Inputs, lead_s: f64) -> (Vec<Due>, Vec<String>) {
    let (now, mut out, mut standing) = (inputs.clock.now, Vec::new(), Vec::new());
    let mut take = |kind: Kind, name: &str, word: &str, day: Option<&String>, split: Vec<String>| {
        let Some((day, end)) = day.and_then(|d| inputs.clock.day_end(d).map(|e| (d, e))) else { return };
        standing.push(format!("{}:{name}:{day}:", kind.word()));
        if let Some(phase) = phase(end, now, lead_s) {
            out.push(Due { kind, name: name.to_owned(), word: word.to_owned(), day: day.clone(), end, phase, split });
        }
    };
    for w in inputs.words.values() {
        take(Kind::Word, &w.name, &w.word, w.valid_until.as_ref(), Vec::new());
    }
    for b in inputs.budgets.values() {
        take(Kind::Budget, &b.family, &b.word, b.valid_until.as_ref(), b.weights.iter().map(|(s, _)| s.clone()).collect());
    }
    (out, standing)
}

/// The board's note for a seat whose cap fell because a word ended: its own word, else its family's word, else its
/// family's lane budget, when that one is expired. None when the seat's own word stands or no ended word names it.
pub fn expired_word(inputs: &Inputs, seat: &str, family: Option<&str>) -> Option<String> {
    if inputs.words.get(seat).is_some_and(|w| w.standing().is_some()) {
        return None;
    }
    let word = |name: &str| inputs.words.get(name).filter(|w| w.state == State::Expired)
        .and_then(|w| Some(format!("word expired {} ({})", w.valid_until.as_deref()?, w.word)));
    let budget = |family: &str| inputs.budgets.get(family).filter(|b| b.state == State::Expired)
        .and_then(|b| Some(format!("family budget expired {} ({})", b.valid_until.as_deref()?, b.word)));
    word(seat).or_else(|| family.and_then(|f| word(f).or_else(|| budget(f))))
}

/// What a pass has told: once-key -> the instant a tell took it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Told {
    #[serde(default)]
    told: BTreeMap<String, f64>,
}

fn load(path: &Path, max: u64) -> Result<Told, String> {
    match fleetd_infra::fs::read_no_follow(path, max, false) {
        Ok((bytes, _)) => fleetd_infra::json::decode::<Told>(&bytes).map_err(|e| format!("{} does not read ({e})", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Told::default()),
        Err(e) => Err(format!("{} did not read ({e})", path.display())),
    }
}

fn save(path: &Path, told: &Told) -> Result<(), String> {
    let bytes = fleetd_infra::json::encode(told).map_err(|e| e.to_string())?;
    path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{} was not replaced: {e}", path.display()))
}

/// The lead a seat's record names, other than the seat itself.
fn record_lead(inputs: &Inputs, seat: &str) -> Option<String> {
    let reg = inputs.register.as_ref().ok()?;
    let lead = reg.get(seat)?.record.as_ref()?.get("lead")?.as_str()?.trim();
    (!lead.is_empty() && lead != seat).then(|| lead.to_owned())
}

/// The seats a notice goes to (in order, once each); empty when no seat owns it.
fn owners(inputs: &Inputs, d: &Due, escalation: Option<String>) -> Vec<String> {
    let reg = inputs.register.as_ref().ok();
    let seats: Vec<String> = match d.kind {
        Kind::Word => vec![d.name.clone()],
        Kind::Budget => d.split.clone(),
    };
    let mut out: Vec<String> = Vec::new();
    for seat in seats.iter().filter(|s| reg.is_some_and(|r| r.contains_key(*s))) {
        out.push(seat.clone());
        out.extend(record_lead(inputs, seat));
    }
    if out.is_empty() {
        out.extend(escalation.filter(|l| !l.trim().is_empty()));
    }
    let mut seen = Vec::new();
    out.retain(|s| {
        let fresh = !seen.contains(s);
        seen.push(s.clone());
        fresh
    });
    out
}

/// Owned register seats whose `<seat>.json` did not read (so their record lead is UNKNOWN).
fn unread_seats(inputs: &Inputs, d: &Due) -> Vec<String> {
    let Ok(reg) = inputs.register.as_ref() else { return Vec::new() };
    let seats: &[String] = match d.kind {
        Kind::Word => std::slice::from_ref(&d.name),
        Kind::Budget => &d.split,
    };
    seats.iter().filter(|s| reg.get(*s).is_some_and(|seat| seat.record.is_none())).cloned().collect()
}

/// The notice's words: fixed for its once-key, so a retry carries the same words (a keyed row refuses other words).
fn text(d: &Due) -> String {
    let what = match d.kind {
        Kind::Word => format!("cap word {} (subagent_cap.by_family)", d.word),
        Kind::Budget => format!("family lane budget {} (subagent_cap.family_lanes)", d.word),
    };
    let renew = match d.kind {
        Kind::Word => format!("renew with `fleet capacity set {} <n> --because TEXT --until YYYY-MM-DD`", d.name),
        Kind::Budget => "renew it with a new valid_until on its subagent_cap.family_lanes word".to_owned(),
    };
    let at = crate::clock::utc_stamp(d.end);
    match d.phase {
        Phase::Pre => format!("[cap] {what} ends with its day {} (at {at}); then its seats fall to the next word or \
                               subagent_cap.default. To keep it, {renew}.", d.day),
        Phase::Expired => format!("[cap] {what} EXPIRED with its day {} (at {at}); its seats now read the next word or \
                                   subagent_cap.default (`fleet capacity board` names it, cap_expired). To restore it, {renew}.", d.day),
    }
}

/// One pass: tell every word owed a notice that no record says was told, and keep the record. -> {told, owed, errors}.
/// Fails closed (Err, nothing told) on settings, register, zone, bound or record that did not read.
pub(crate) fn pass(root: &Path, now: f64, doors: &Doors) -> Result<Value, String> {
    let inputs = Inputs::load(root, now);
    pass_with_inputs(root, &inputs, doors)
}

/// Same as [`pass`], reusing already-loaded [`Inputs`] (when `probe` did not mutate settings in the same tick).
pub(crate) fn pass_with_inputs(root: &Path, inputs: &Inputs, doors: &Doors) -> Result<Value, String> {
    let now = inputs.clock.now;
    let s = inputs.settings.as_ref().map_err(|why| format!("cap expiry notice UNKNOWN: settings unread ({why}); nothing told"))?;
    let _ = inputs.register.as_ref().map_err(|why| format!("cap expiry notice UNKNOWN: register unread ({why}); nothing told"))?;
    if let Some(note) = &inputs.clock.zone_note {
        return Err(format!("cap expiry notice UNKNOWN: {note}; a day's end is not read, nothing told"));
    }
    let lead_s = s.number(LEAD_KEY).filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| format!("cap expiry notice UNKNOWN: {LEAD_KEY} does not read as seconds; nothing told"))?;
    let max = s.number(STATE_MAX_KEY).filter(|n| n.is_finite() && *n >= 1.0 && *n <= u64::MAX as f64)
        .ok_or_else(|| format!("cap expiry notice UNKNOWN: {STATE_MAX_KEY} does not read as bytes; nothing told"))? as u64;
    let path = s.path(root, STATE_KEY);
    let mut told = load(&path, max).map_err(|why| format!("cap expiry notice UNKNOWN: its record {why}; nothing told"))?;
    let (owed, standing) = due(inputs, lead_s);
    let before = told.told.len();
    told.told.retain(|k, _| standing.iter().any(|p| k.starts_with(p.as_str())));
    let mut rec = json!({"told": [], "owed": [], "errors": []});
    let push = |rec: &mut Value, k: &str, v: Value| {
        if let Some(list) = rec[k].as_array_mut() {
            list.push(v);
        }
    };
    let mut moved = told.told.len() != before;
    let pending: Vec<&Due> = owed.iter().filter(|d| !told.told.contains_key(&d.key())).collect();
    for d in pending {
        let key = d.key();
        let words = text(d);
        let to = owners(inputs, d, doors.lead.as_ref().and_then(|l| l()));
        let unread = unread_seats(inputs, d);
        for seat in &unread {
            push(&mut rec, "errors", json!(format!("cap expiry notice {key}: seat {seat} record unread; lead unknown")));
        }
        let (mut took, mut incomplete) = (Vec::new(), !unread.is_empty());
        match &doors.tell {
            Some(tell) => {
                for seat in &to {
                    let seat_key = format!("{key}:{seat}");
                    if told.told.contains_key(&seat_key) {
                        continue;
                    }
                    match tell(seat, &words, &format!("cap-expiry:{key}:{seat}")) {
                        Ok(()) => {
                            told.told.insert(seat_key, now);
                            moved = true;
                            took.push(seat.clone());
                        }
                        Err(why) => {
                            incomplete = true;
                            push(&mut rec, "errors", json!(format!("cap expiry notice {key} to {seat} not told: {why}")));
                        }
                    }
                }
            }
            None if !to.is_empty() => {
                incomplete = true;
                push(&mut rec, "owed", json!(format!("{key}: no tell on this call")));
            }
            None => {}
        }
        if to.is_empty() {
            match &doors.push {
                Some(p) if p(&words, "notice", "fleetd capacity probe", "cap word expiry") => took.push("owner".into()),
                Some(_) => {
                    incomplete = true;
                    push(&mut rec, "errors", json!(format!("cap expiry notice {key}: no seat owns it and the owner push was not taken")));
                }
                None => {
                    incomplete = true;
                    push(&mut rec, "owed", json!(format!("{key}: no seat owns it and no owner push on this call")));
                }
            }
        }
        if !took.is_empty() {
            push(&mut rec, "told", json!({"key": key, "to": took, "text": words}));
        }
        if !incomplete {
            let prefix = format!("{key}:");
            told.told.retain(|k, _| !k.starts_with(&prefix));
            told.told.insert(key, now);
            moved = true;
        }
    }
    if moved {
        save(&path, &told).map_err(|why| format!("cap expiry notice: its record {why}"))?;
    }
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::Seat;
    use crate::clock::Clock;
    use crate::settings::Settings;
    use std::sync::{Arc, Mutex};

    const NOON: f64 = 1_796_644_800.0;
    const END: f64 = 1_796_688_000.0;

    fn seat(name: &str, lead: Option<&str>) -> (String, Seat) {
        let record = json!({"seat": name, "family": "codex", "lead": lead});
        (name.to_owned(), Seat { name: name.into(), family: Ok("codex".into()), project: None, gone: None, record: Some(record) })
    }

    fn inputs(now: f64, words: &[&str]) -> Inputs {
        let s = Settings::from_doc(json!({"subagent_cap.by_family": words}).as_object().cloned().unwrap());
        let register = [seat("seat-a", Some("lead-1")), seat("seat-far", None)].into_iter().collect();
        Inputs::new(Clock::utc(now), Ok(s), Ok(register), Ok(BTreeMap::new()))
    }

    #[test]
    fn a_word_is_pre_within_the_lead_then_expired_and_far_words_owe_nothing() {
        let words = ["seat-a=6:valid_until=2026-12-07", "seat-far=3:valid_until=2099-12-31", "seat-b=2"];
        assert_eq!(END - NOON, 43_200.0, "the fixture's word ends 12 h after its noon");
        let (due_now, standing) = due(&inputs(NOON, &words), 86_400.0);
        assert_eq!(due_now.len(), 1, "{due_now:?}");
        assert_eq!((due_now[0].name.as_str(), due_now[0].phase, due_now[0].end), ("seat-a", Phase::Pre, END));
        assert_eq!(standing.len(), 2, "a word with no valid_until keeps no record: {standing:?}");
        let (due_after, _) = due(&inputs(END, &words), 86_400.0);
        assert_eq!(due_after.iter().map(|d| (d.name.as_str(), d.phase)).collect::<Vec<_>>(), [("seat-a", Phase::Expired)]);
        assert!(due(&inputs(NOON, &words), 3_600.0).0.is_empty(), "12 h out is past a 1 h lead");
        assert_eq!(phase(END, END - 1.0, 0.0), None);
    }

    #[test]
    fn owners_are_the_seat_and_its_record_lead_else_the_escalation_lead() {
        let i = inputs(END, &["seat-a=6:valid_until=2026-12-07", "codex=6:valid_until=2026-12-05"]);
        let (d, _) = due(&i, 86_400.0);
        let by = |n: &str| d.iter().find(|x| x.name == n).cloned().unwrap();
        assert_eq!(owners(&i, &by("seat-a"), Some("esc".into())), ["seat-a", "lead-1"]);
        assert_eq!(owners(&i, &by("codex"), Some("esc".into())), ["esc"]);
        assert!(owners(&i, &by("codex"), None).is_empty());
    }

    #[test]
    fn the_board_names_the_ended_word() {
        let i = inputs(END, &["seat-a=6:valid_until=2026-12-07", "codex=6:valid_until=2026-12-05", "seat-far=3:valid_until=2099-12-31"]);
        assert_eq!(expired_word(&i, "seat-a", Some("codex")).as_deref(), Some("word expired 2026-12-07 (seat-a=6:valid_until=2026-12-07)"));
        assert_eq!(expired_word(&i, "seat-z", Some("codex")).as_deref(), Some("word expired 2026-12-05 (codex=6:valid_until=2026-12-05)"));
        assert_eq!(expired_word(&i, "seat-far", None), None, "a word standing names nothing");
        assert_eq!(expired_word(&i, "seat-far", Some("codex")), None, "a standing seat word overrides an expired family word");
    }

    type Log = Arc<Mutex<Vec<(String, String, String)>>>;

    fn doors(log: &Log) -> Doors {
        let log = Arc::clone(log);
        let tell: fleetd_bones::bnw::Tell = Arc::new(move |to: &str, text: &str, key: &str| {
            log.lock().unwrap().push((to.into(), text.into(), key.into()));
            Ok(())
        });
        Doors { tell: Some(tell), push: None, lead: None }
    }

    fn root(words: &[&str]) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("capexpiry-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::write(dir.join("seats/seat-a.json"), json!({"seat": "seat-a", "family": "codex", "lead": "lead-1"}).to_string()).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"subagent_cap.by_family": words, "clock.zone": "UTC"}).to_string()).unwrap();
        dir
    }

    #[test]
    fn repeated_passes_tell_one_pre_then_one_expired_and_a_far_word_nothing() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07", "seat-far=3:valid_until=2099-12-31"]);
        let log: Log = Arc::default();
        for t in [NOON, NOON + 300.0, NOON + 600.0, END - 1.0] {
            let rec = pass(&dir, t, &doors(&log)).expect("a pass");
            assert!(rec["errors"].as_array().unwrap().is_empty(), "{rec}");
        }
        let pre: Vec<_> = log.lock().unwrap().clone();
        assert_eq!(pre.iter().map(|(to, _, _)| to.as_str()).collect::<Vec<_>>(), ["seat-a", "lead-1"], "{pre:?}");
        assert!(pre[0].1.starts_with("[cap] cap word seat-a=6:valid_until=2026-12-07 (subagent_cap.by_family) ends with its day 2026-12-07"), "{pre:?}");
        assert_eq!(pre[0].2, "cap-expiry:word:seat-a:2026-12-07:pre:seat-a");
        for t in [END, END + 300.0, END + 86_400.0] {
            pass(&dir, t, &doors(&log)).expect("a pass");
        }
        let all = log.lock().unwrap().clone();
        let expired: Vec<_> = all[2..].iter().map(|(to, text, _)| (to.as_str(), text.contains("EXPIRED"))).collect();
        assert_eq!(expired, [("seat-a", true), ("lead-1", true)], "{all:?}");
        assert!(all.iter().all(|(_, text, _)| !text.contains("seat-far")), "{all:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_rules_file_tells_nothing_and_never_says_expired() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07"]);
        std::fs::write(dir.join("settings.json"), b"{not json").unwrap();
        let log: Log = Arc::default();
        let why = pass(&dir, END + 60.0, &doors(&log)).expect_err("fails closed");
        assert!(why.starts_with("cap expiry notice UNKNOWN: settings unread"), "{why}");
        assert!(log.lock().unwrap().is_empty());
        // The record that does not read tells nothing either (a second notice is never the cost of a lost record).
        std::fs::write(dir.join("settings.json"), json!({"subagent_cap.by_family": ["seat-a=6:valid_until=2026-12-07"], "clock.zone": "UTC"}).to_string()).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/cap-expiry-notice.json"), b"[").unwrap();
        let why = pass(&dir, END + 60.0, &doors(&log)).expect_err("fails closed");
        assert!(why.contains("its record"), "{why}");
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_delivery_failure_retries_only_the_missed_owner_without_duplicating_the_delivered_one() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07"]);
        let log: Log = Arc::default();
        let fail_lead = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (log_c, fail_c) = (Arc::clone(&log), Arc::clone(&fail_lead));
        let d = Doors {
            tell: Some(Arc::new(move |to: &str, text: &str, key: &str| {
                if to == "lead-1" && fail_c.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err("room lock busy".into());
                }
                log_c.lock().unwrap().push((to.into(), text.into(), key.into()));
                Ok(())
            })),
            push: None,
            lead: None,
        };
        let first = pass(&dir, NOON, &d).expect("pass 1 returns record with partial error");
        assert_eq!(first["errors"].as_array().unwrap().len(), 1, "{first}");
        assert_eq!(log.lock().unwrap().iter().map(|(to, _, _)| to.as_str()).collect::<Vec<_>>(), ["seat-a"]);
        fail_lead.store(false, std::sync::atomic::Ordering::Relaxed);
        let second = pass(&dir, NOON + 300.0, &d).expect("pass 2 retries lead-1");
        assert!(second["errors"].as_array().unwrap().is_empty(), "{second}");
        let third = pass(&dir, NOON + 600.0, &d).expect("pass 3 is a no-op");
        assert!(third["told"].as_array().unwrap().is_empty(), "{third}");
        let all: Vec<String> = log.lock().unwrap().iter().map(|(to, _, _)| to.clone()).collect();
        assert_eq!(all, ["seat-a", "lead-1"], "lead-1 retried once, seat-a never duplicated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_register_or_seat_record_fails_closed_without_misrouting_or_dropping_its_lead() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07"]);
        let log: Log = Arc::default();
        let pushed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pushed_c = Arc::clone(&pushed);
        let mut d = doors(&log);
        d.lead = Some(Arc::new(|| Some("esc-lead".into())));
        d.push = Some(Arc::new(move |_, _, _, _| {
            pushed_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        }));
        // Replace seats dir with a regular file so fs::read_dir fails with ENOTDIR even under uid 0 (Docker/Colab root).
        let seats = dir.join("seats");
        let seats_bak = dir.join("seats.bak");
        std::fs::rename(&seats, &seats_bak).unwrap();
        std::fs::write(&seats, b"not a directory").unwrap();
        let blind = std::fs::read_dir(&seats).is_err();
        let res = pass(&dir, END + 60.0, &d);
        std::fs::remove_file(&seats).unwrap();
        std::fs::rename(&seats_bak, &seats).unwrap();
        assert!(blind, "regular file at seats path must fail read_dir even as root");
        let why = res.expect_err("unreadable register must fail closed");
        assert!(why.contains("register unread"), "{why}");
        assert!(log.lock().unwrap().is_empty(), "nothing told while register unreadable: {:?}", log.lock().unwrap());
        assert_eq!(pushed.load(std::sync::atomic::Ordering::Relaxed), 0, "owner push must not fire");
        // When Unix permissions are enforced (non-root), also verify chmod 0o000 (EACCES) fails closed identically.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&seats, std::fs::Permissions::from_mode(0o000)).unwrap();
            let perm_res = std::fs::read_dir(&seats).is_err().then(|| pass(&dir, END + 60.0, &d));
            std::fs::set_permissions(&seats, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = perm_res {
                let why = res.expect_err("chmod-000 register must fail closed");
                assert!(why.contains("register unread"), "{why}");
                assert!(log.lock().unwrap().is_empty(), "nothing told while register chmod 000: {:?}", log.lock().unwrap());
                assert_eq!(pushed.load(std::sync::atomic::Ordering::Relaxed), 0, "owner push must not fire on chmod 000");
            }
        }
        // Once readable again, both seat-a and lead-1 receive the notice (not esc-lead).
        let ok = pass(&dir, END + 120.0, &d).expect("recovers once register readable");
        assert!(ok["errors"].as_array().unwrap().is_empty(), "{ok}");
        assert_eq!(log.lock().unwrap().iter().map(|(to, _, _)| to.as_str()).collect::<Vec<_>>(), ["seat-a", "lead-1"]);
        let _ = std::fs::remove_dir_all(&dir);

        // Single corrupt seat record: seat-a is told, error reported, and lead-1 is told once record recovers.
        let dir2 = root(&["seat-a=6:valid_until=2026-12-07"]);
        std::fs::write(dir2.join("seats/seat-a.json"), b"{not json").unwrap();
        let log2: Log = Arc::default();
        let r1 = pass(&dir2, END + 60.0, &doors(&log2)).expect("pass with corrupt seat record");
        assert!(r1["errors"].as_array().unwrap().iter().any(|e| e.as_str().unwrap_or("").contains("record unread")), "{r1}");
        assert_eq!(log2.lock().unwrap().iter().map(|(to, _, _)| to.as_str()).collect::<Vec<_>>(), ["seat-a"]);
        std::fs::write(dir2.join("seats/seat-a.json"), json!({"seat": "seat-a", "family": "codex", "lead": "lead-1"}).to_string()).unwrap();
        let r2 = pass(&dir2, END + 120.0, &doors(&log2)).expect("lead-1 notified after seat record recovers");
        assert!(r2["errors"].as_array().unwrap().is_empty(), "{r2}");
        assert_eq!(log2.lock().unwrap().iter().map(|(to, _, _)| to.as_str()).collect::<Vec<_>>(), ["seat-a", "lead-1"]);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn a_corrupt_state_max_bytes_setting_fails_closed_before_telling_anyone() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07"]);
        let log: Log = Arc::default();
        for bad in [json!(0), json!(-5), json!("bad")] {
            std::fs::write(
                dir.join("settings.json"),
                json!({"subagent_cap.by_family": ["seat-a=6:valid_until=2026-12-07"], "clock.zone": "UTC", STATE_MAX_KEY: bad}).to_string(),
            )
            .unwrap();
            let why = pass(&dir, END + 60.0, &doors(&log)).expect_err("bad state_max_bytes must fail closed");
            assert!(why.contains(STATE_MAX_KEY), "{why}");
            assert!(log.lock().unwrap().is_empty(), "nothing told on bad {bad}: {:?}", log.lock().unwrap());
            assert!(!dir.join(".state/cap-expiry-notice.json").exists(), "no state file written on bad {bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
