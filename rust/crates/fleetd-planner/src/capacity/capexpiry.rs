//! The cap word expiry notice: a time-bounded capacity word (`subagent_cap.by_family` or `subagent_cap.family_lanes` with `valid_until`) never ends silently.
//!
//! THE PASS (`pass`, run by the capacity probe's clock body, probe.rs `Pass`, every `capacity.probe_interval_s`): each word
//! carrying a `valid_until` is told to its owners twice, once when its day ends within 24 h (86 400 s)
//! (PRE) and once when it has ended (EXPIRED). A word first seen already ended is told EXPIRED alone. Owners: a word naming
//! a register seat goes to that seat and to the lead its record names; a family budget goes to its split seats and their
//! leads; each goes to the seat that set it, and to every seat running helpers whose cap falls with it. A word none of
//! these own goes to the escalation lead, else to the owner's phone. It names what each seat's cap falls to, and the
//! helpers that seat runs now when they are more than that.
//!
//! What stood two days or less is told two hours before, or at half its span when that is shorter; one shorter than
//! a day that names nobody is a machine's own window and is told to nobody. For a setter at rest or gone its lead
//! hears, for the owner the holder of `layer:tokens`. What ends at one instant is one message to each, sent when
//! the first of it is due.
//!
//! A change of a key whose catalog entry says `"tell": "lead"` (`changes`) is told to the lead, once: who, what, until when
//! and why, from the ledger's row on, however long nobody could be told. It refuses nothing. A key whose change nobody else would see, such as who counts as the owner at sign-in, takes the flag.
//!
//! Each (kind, name, valid_until, phase) is told once: `capacity.expiry_notice_state_file` records it once a tell took
//! it, and each tell carries that same key, so a retry after a lost record writes no second row (the state file keeps
//! its first words until every recipient took them, since the counts move and a keyed row refuses other words). A record whose word left the settings is dropped.
//!
//! FAIL CLOSED: settings that do not read, an owner zone that did not load (a UTC day would end hours early), an unreadable
//! seat register, an invalid state bound, or a state file that does not read tell nothing and say UNKNOWN; a word is never
//! said expired on a reading that did not read. Partial recipient delivery records only the recipients that took it and
//! retries the rest on the next pass.
//!
//! THE BOARD (`expired_word`): a seat whose own word, family word or family budget ended reads `cap_expired`
//! ("word expired <day> (<word>)") beside the cap it fell to.

use crate::capacity::{Cap, Inputs, Limit};
use crate::settingends::{ends, Ends};
use crate::words::State;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The tell and the owner push a pass delivers through (bound on duty 5's clock; an on-demand pass has neither, and
/// whatever it owes waits in the state file for the next pass).
#[derive(Clone, Default)]
pub(crate) struct Doors {
    pub tell: Option<fleetd_bones::bnw::Tell>,
    pub push: Option<crate::Push>,
    /// The escalation lead: who a cap word's expiry notice goes to when no seat owns the word.
    pub lead: Option<crate::agentcost::Lead>,
    /// The fab home, whose settings' timed values end too (settingends.rs); None reads the fleet's alone.
    pub fab: Option<std::path::PathBuf>,
}

/// A seat's running helpers from its fresh free-slots memo (`stopguard.slots_memo_s`).
fn running(root: &Path, s: &crate::settings::Settings, seat: &str, now: f64) -> Option<u64> {
    let path = crate::seatlive::memo_path(&s.path(root, "planner.slots_dir"), seat);
    let max = s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64;
    // fail-open-allow: a seat whose memo does not read has no running count (None), which the notice's line says as
    // "running unread"; nothing is admitted or capped on it
    let memo = crate::reading::memo_at(&path, max).ok()??;
    let fresh = (0.0..s.number("stopguard.slots_memo_s").unwrap_or_default()).contains(&(now - memo.at));
    fresh.then(|| memo.running.and_then(|n| u64::try_from(n).ok())).flatten()
}

/// Seconds before its end that a word is told at the earliest (24 h), and after it at the latest.
const LEAD_S: f64 = 86_400.0;

/// How long before its end a word that stands `span` seconds is told; None is a write no ledger row dates.
fn lead_of(span: Option<f64>) -> f64 {
    span.filter(|s| *s <= 2.0 * LEAD_S).map_or(LEAD_S, |s| (s / 2.0).min(7200.0))
}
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
    /// The words and the recipients of each notice some recipient has not taken yet.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    words: BTreeMap<String, (String, Vec<String>)>,
    /// When each end that waits is told, and the mark of what ends: the ledger is not read again for it until then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wait: BTreeMap<String, (String, f64)>,
    /// The last settings-ledger row done with, by "<fleet|fab>:<key>", of each key whose changes the lead hears of.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    heard: BTreeMap<String, String>,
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

/// The seats a notice goes to (in order, once each): the word's seats and their leads, then `more` (who set it, who it
/// hits); empty when no seat owns it.
fn owners(inputs: &Inputs, d: &Due, more: &[String], escalation: Option<String>) -> Vec<String> {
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
    out.extend(more.iter().cloned());
    if out.is_empty() {
        out.extend(escalation.filter(|l| !l.trim().is_empty()));
    }
    once_each(out)
}

fn once_each(mut out: Vec<String>) -> Vec<String> {
    let mut seen = Vec::new();
    out.retain(|s| {
        let fresh = !seen.contains(s);
        seen.push(s.clone());
        fresh
    });
    out
}

/// A register seat that has not retired: one a tell can reach.
fn live(inputs: &Inputs, seat: &str) -> bool {
    inputs.register.as_ref().is_ok_and(|r| r.get(seat).is_some_and(|s| s.gone.is_none()))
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

/// One notice ready to tell.
struct Notice {
    key: String,
    text: String,
    to: Vec<String>,
    /// Seats whose record did not read, so a recipient may be missing.
    unread: Vec<String>,
    /// Nobody to tell is the answer here, never the owner's phone.
    quiet: bool,
    /// The instant and phase of an end: a recipient's notices of one such are one message. Empty for any other notice.
    with: String,
}

/// What a word's end does to one seat.
struct Hit {
    seat: String,
    from: Limit,
    to: Cap,
    /// Its running helpers, when its own count is fresh.
    running: Option<u64>,
}

impl Hit {
    fn over(&self) -> u64 {
        match (self.running, &self.to.limit) {
            (Some(n), Limit::Lanes(cap)) => n.saturating_sub(*cap),
            _ => 0,
        }
    }

    fn falls(&self) -> bool {
        match (&self.from, &self.to.limit) {
            (Limit::Lanes(a), Limit::Lanes(b)) => b < a,
            (Limit::Uncapped, Limit::Lanes(_)) => true,
            _ => false,
        }
    }

    fn said(&self) -> String {
        let run = match (self.running, self.over()) {
            (None, _) => "running unread".into(),
            (Some(n), 0) => format!("running {n}"),
            (Some(n), over) => format!("RUNNING {n}, {over} OVER"),
        };
        format!("{} {} to {} ({}), {run}", self.seat, lanes(&self.from), lanes(&self.to.limit), self.to.source.chars().take(80).collect::<String>())
    }
}

fn lanes(l: &Limit) -> String {
    match l {
        Limit::Lanes(n) => n.to_string(),
        Limit::Uncapped => "uncapped".into(),
        Limit::Unknown => "UNKNOWN".into(),
    }
}

/// Each seat whose cap moves as `d`'s day ends, the farthest over its new cap first: the door's own answer one second
/// before that instant against the one at it. A word that names no seat and no family (a provider, the pool) is every
/// seat's that moves.
fn hits(root: &Path, inputs: &Inputs, d: &Due) -> Vec<Hit> {
    let (Ok(reg), Ok(s)) = (&inputs.register, &inputs.settings) else { return Vec::new() };
    let named = |seat: &str, family: Option<&str>| seat == d.name || family == Some(d.name.as_str()) || d.split.iter().any(|x| x == seat);
    let known = reg.iter().any(|(n, x)| named(n, x.family.as_deref().ok()));
    let (before, after) = (inputs.at(d.end - 1.0), inputs.at(d.end));
    let mut out: Vec<Hit> = reg.iter()
        .filter(|(n, x)| x.gone.is_none() && (!known || named(n, x.family.as_deref().ok())))
        .filter_map(|(n, _)| {
            let cap = |i: &Inputs| i.limit(n).unwrap_or_else(|why| Cap { limit: Limit::Unknown, source: why.text });
            let (from, to) = (cap(&before).limit, cap(&after));
            (from != to.limit).then(|| Hit { seat: n.clone(), from, to, running: running(root, s, n, inputs.clock.now) })
        })
        .collect();
    out.sort_by_key(|h| (std::cmp::Reverse(h.over()), std::cmp::Reverse(h.running), h.seat.clone()));
    out
}

/// The hits as the notice says them: each seat with a fresh count (12 at most) and the word's own seat, the rest counted.
fn said_hits(d: &Due, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return "No seat's cap moves with it.".into();
    }
    let (told, rest): (Vec<&Hit>, Vec<&Hit>) = hits.iter().partition(|h| h.running.is_some() || h.seat == d.name);
    let mut parts: Vec<String> = told.iter().take(12).map(|h| h.said()).collect();
    if told.len() > 12 {
        parts.push(format!("{} more", told.len() - 12));
    }
    if !rest.is_empty() {
        parts.push(format!("{} with no fresh running count", rest.len()));
    }
    format!("Caps {}: {}.", if d.phase == Phase::Pre { "will move" } else { "moved" }, parts.join("; "))
}

/// Who wrote what ends, and when: each writer once, by its first write of it.
type Set = Result<Vec<(String, Option<f64>)>, String>;
/// A settings ledger's rows of the keys one pass asks for, by key.
type Rows = Result<BTreeMap<String, Vec<Value>>, String>;

/// The last write `by` recognises in `key`'s ledger rows: who, and when.
fn setter(rows: &Rows, key: &str, by: impl Fn(&Value) -> bool) -> Set {
    let rows = rows.as_ref().map_err(Clone::clone)?.get(key);
    Ok(rows.into_iter().flatten().rev().find(|r| r["op"] != "lapse" && by(r)).and_then(|r| {
        Some((r["who"].as_str()?.to_owned(), r["ts"].as_str().and_then(fleetd_infra::time::parse_ts_epoch)))
    }).into_iter().collect())
}

/// How long what ends has stood, by the first of its writers.
fn span(set: &Set, end: f64) -> Option<f64> {
    set.as_ref().ok()?.iter().filter_map(|(_, at)| *at).reduce(f64::min).map(|at| end - at)
}

/// Who set it, as the notice's last sentence.
fn said_setter(who: &Set) -> String {
    match who {
        Ok(who) if !who.is_empty() => format!(" Set by {}.", who.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>().join(", ")),
        Ok(_) => " No ledger row names who set it.".into(),
        Err(why) => format!(" Who set it is UNKNOWN ({why})."),
    }
}

/// Whether `who` is a registered seat (even if resting or gone) or an owner name, rather than an internal daemon.
fn is_person_or_seat(inputs: &Inputs, who: &str) -> bool {
    if inputs.register.as_ref().is_ok_and(|r| r.contains_key(who)) {
        return true;
    }
    inputs.settings.as_ref().ok().is_some_and(|s| {
        fleetd_infra::owner_wait::is_owner_name(&fleetd_infra::owner_wait::owner_names(s.doc().get("chat.owner_names")), who)
    })
}

/// Who hears for `who`, the writer of a setting: that seat itself; its lead while it rests or once it is gone; the holder of
/// `layer:tokens` for the owner, who is never written to. None for a machine, or when nobody is left.
fn hearer(root: &Path, inputs: &Inputs, who: &str) -> Option<String> {
    let now = inputs.clock.now;
    let works = |seat: &str| live(inputs, seat) && !crate::autoswitch::resting(root, seat, now);
    if works(who) {
        return Some(who.to_owned());
    }
    let doc = inputs.settings.as_ref().ok()?.doc();
    let owner = fleetd_infra::owner_wait::is_owner_name(&fleetd_infra::owner_wait::owner_names(doc.get("chat.owner_names")), who);
    let next = if owner { fleetd_bones::holder::Holders::read(doc, now).named("layer:tokens").map(str::to_owned) } else { record_lead(inputs, who) };
    next.filter(|l| works(l))
}

/// The mode and lanes the planner sets for the pools a `capacity.mode_words` word names, judged now without that word.
fn modes_after(root: &Path, inputs: &Inputs, e: &Ends) -> String {
    let (Ok(s), now) = (&inputs.settings, inputs.clock.now) else { return String::new() };
    let mut doc = s.doc().clone();
    match e.after() {
        Some(words) => doc.insert(e.setting.clone(), json!(words)),
        None => doc.remove(&e.setting),
    };
    let mut then = inputs.at(now);
    then.settings = Ok(crate::settings::Settings::from_doc(doc));
    let room = crate::reading::Room::load(root, &then.settings, now);
    let modes = crate::reading::look_modes(&then, &room, now).unwrap_or_default();
    let family = |w: &str| crate::modes::family_word(w.split(['=', '@']).next().unwrap_or_default().trim(), s);
    let gone: Vec<String> = e.moved().0.iter().map(|w| family(w)).collect();
    let said: Vec<String> = modes.values().filter(|m| gone.contains(&family(&m.family))).map(|m| {
        format!("{} {}, {} lanes", m.family, m.mode, m.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string()))
    }).collect();
    format!(" The planner's own number without it, read now: {}.", if said.is_empty() { "UNKNOWN, no pool of it read".to_owned() } else { said.join("; ") })
}

/// The timed writes of `home` seen before their end (already told or still waiting for their lead), or whose end notice
/// is still owed, that the gc loop has since taken out of the file (its `lapse` row). One told after its end as well only
/// keeps its record, in `standing`.
fn lapsed(name: &'static str, home: &Path, told: &Told, now: f64, standing: &mut Vec<String>) -> Result<Vec<Ends>, String> {
    let head = format!("timed:{name}:");
    let mut seen = std::collections::BTreeSet::new();
    let mut out: Vec<Ends> = Vec::new();
    // A failed end notice leaves only its `:expired` wait behind: read that too, or it is never told again.
    for of in told.told.keys().chain(told.wait.keys()).filter_map(|k| {
        let rest = k.strip_prefix(&head)?;
        Some(rest.split_once(":pre").or_else(|| rest.split_once(":expired"))?.0)
    }) {
        if !seen.insert(of) {
            continue;
        }
        let Some((setting, end)) = of.rsplit_once(':') else { continue };
        let Some(at) = crate::clock::parse_instant(end).filter(|t| *t <= now && *t > now - LEAD_S) else { continue };
        if told.told.contains_key(&format!("{head}{of}:expired")) {
            standing.push(format!("{head}{of}:"));
            continue;
        }
        let ended = |r: &Value| fleetd_infra::settings_until::parse_until_value(&r["until"]).is_some_and(|t| crate::clock::instant(t) == end);
        if let Some(row) = crate::settings::ledger_rows(home, setting)?.into_iter().rev().find(|r| r["op"] == "lapse" && ended(r)) {
            out.push(Ends { home: name, setting: setting.to_owned(), at, value: row["change"][0].clone(), back: Some(Some(row["change"][1].clone())), words: Vec::new() });
        }
    }
    Ok(out)
}

/// One end not told yet in the phase it is in.
enum Owed<'a> {
    Cap(&'a Due),
    Timed(Ends),
}

impl Owed<'_> {
    fn end(&self) -> f64 {
        match self {
            Owed::Cap(d) => d.end,
            Owed::Timed(e) => e.at,
        }
    }

    fn key(&self, now: f64) -> String {
        match self {
            Owed::Cap(d) => d.key(),
            Owed::Timed(e) => e.key(now),
        }
    }

    /// The home and the setting that hold it.
    fn of(&self) -> (&'static str, &str) {
        match self {
            Owed::Cap(Due { kind: Kind::Word, .. }) => ("fleet", crate::capacity::WORDS_KEY),
            Owed::Cap(_) => ("fleet", crate::capacity::LANES_KEY),
            Owed::Timed(e) => (e.home, &e.setting),
        }
    }

    /// What stands until then, so a value written anew is timed anew.
    fn mark(&self) -> String {
        let what = match self {
            Owed::Cap(d) => d.word.clone(),
            Owed::Timed(e) => format!("{}{}", e.value, e.words.join(",")),
        };
        fleetd_infra::crypto::sha256_hex(what.as_bytes())
    }

    fn set(&self, rows: &Rows) -> Set {
        match self {
            Owed::Cap(d) => {
                let holds = |v: &Value| v.as_array().or_else(|| v["add"].as_array()).is_some_and(|a| a.iter().any(|w| w == d.word.as_str()));
                setter(rows, self.of().1, |r| holds(&r["change"][1]) && !holds(&r["change"][0]))
            }
            // A list's words are each their own writer's: the last one to write the list did not set them all.
            Owed::Timed(e) => {
                let mut out: Vec<(String, Option<f64>)> = Vec::new();
                for word in e.moved().0 {
                    for (who, at) in setter(rows, &e.setting, |r| e.written_by(r, Some(&word)))? {
                        match out.iter_mut().find(|(w, _)| *w == who) {
                            Some((_, first)) => *first = first.zip(at).map(|(a, b)| a.min(b)),
                            None => out.push((who, at)),
                        }
                    }
                }
                if out.is_empty() { setter(rows, &e.setting, |r| e.written_by(r, None)) } else { Ok(out) }
            }
        }
    }

    fn notice(&self, root: &Path, inputs: &Inputs, set: &Set, doors: &Doors) -> Notice {
        let (now, with) = (inputs.clock.now, crate::clock::instant(self.end()));
        let who = set.as_deref().unwrap_or_default();
        let mut to: Vec<String> = who.iter().filter_map(|(w, _)| hearer(root, inputs, w)).collect();
        let lead = || doors.lead.as_ref().and_then(|l| l()).filter(|l| !l.trim().is_empty());
        let (text, unread, mut quiet) = match self {
            Owed::Cap(d) => {
                let hits = hits(root, inputs, d);
                to.extend(hits.iter().filter(|h| h.falls() && h.running.is_some_and(|n| n > 0)).map(|h| h.seat.clone()));
                to.retain(|s| live(inputs, s));
                to = owners(inputs, d, &to, lead());
                (text(d, &said_hits(d, &hits)), unread_seats(inputs, d), false)
            }
            Owed::Timed(e) => {
                to.extend(e.names(|n| live(inputs, n)));
                let more = if e.setting == "capacity.mode_words" { modes_after(root, inputs, e) } else { String::new() };
                let quiet = !who.iter().any(|(w, _)| is_person_or_seat(inputs, w)) && span(set, e.at).is_some_and(|s| s < LEAD_S);
                (e.text(now, shipped(e).as_ref(), &more), Vec::new(), quiet)
            }
        };
        if to.is_empty() && !quiet {
            to.extend(lead());
        }
        quiet = quiet && to.is_empty();
        let with = format!("{with}:{}", if self.end() <= now { "expired" } else { "pre" });
        Notice { key: self.key(now), text: format!("{text}{}", said_setter(set)), to: once_each(to), unread, quiet, with }
    }
}

/// The shipped value of the setting that ends.
fn shipped(e: &Ends) -> Option<Value> {
    use fleetd_store::settings::{catalog::Catalog, val::to_serde};
    let catalog = if e.home == "fab" { Catalog::shipped_merged_arcs().1 } else { Catalog::shipped_fleet_arc() };
    catalog.default_of(&e.setting).map(to_serde)
}

/// Whether the setting reads after its end what it reads before: the same value, or the same `name=` words of a list, whose
/// order says nothing while each name stands once.
fn stays(e: &Ends) -> bool {
    let after = e.back.as_ref().and_then(|b| b.clone().or_else(|| shipped(e)));
    let by_name = |v: &Value| -> Option<BTreeMap<String, String>> {
        let words = v.as_array()?;
        let named: BTreeMap<_, _> = words.iter().filter_map(|w| w.as_str()?.split_once('=')).map(|(n, w)| (n.to_owned(), w.to_owned())).collect();
        (named.len() == words.len()).then_some(named)
    };
    e.words.is_empty() && after.is_some_and(|b| {
        fleetd_infra::settings_until::same_value(&b, &e.value) || by_name(&b).is_some_and(|b| by_name(&e.value) == Some(b))
    })
}

/// The catalog flag that asks for [`changes`]: `"tell": "lead"` on a key's entry.
const TELL: &str = "tell";
const TELL_LEAD: &str = "lead";

/// Each write not told yet to a key of `home` that its catalog entry says the lead hears of: who, what, until when and why, as
/// the settings ledger has them. No write is held for it. The ledger row stands before the file is replaced, so the words
/// say what is being written, not that it took. `heard` keeps, for each such key, the last row that is done with: an outage
/// of any length loses none after it. A key met for the first time starts at its newest row, so no old change is news.
fn changes(name: &str, home: &Path, heard: &mut BTreeMap<String, String>, told: &BTreeMap<String, f64>, standing: &mut Vec<String>, doors: &Doors) -> Result<Vec<Notice>, String> {
    use fleetd_store::settings::{catalog::Catalog, val::Value as Held};
    let catalog = if name == "fab" { Catalog::shipped_merged_arcs().1 } else { Catalog::shipped_fleet_arc() };
    let mut out = Vec::new();
    for key in catalog.all_key_names() {
        if catalog.entry(&key).and_then(|e| e.get(TELL)).and_then(Held::as_str) != Some(TELL_LEAD) {
            continue;
        }
        // A row's place is its instant and how many rows of that instant came before it.
        let mut seen = BTreeMap::new();
        let rows: Vec<(String, Value)> = crate::settings::ledger_rows(home, &key)?.into_iter().map(|row| {
            let ts = row["ts"].as_str().unwrap_or_default().to_owned();
            let nth = seen.entry(ts.clone()).and_modify(|n| *n += 1).or_insert(0);
            (format!("{ts}:{nth}"), row)
        }).collect();
        let of = format!("{name}:{key}");
        let Some(last) = heard.get(&of).cloned() else {
            heard.insert(of, rows.last().map(|(place, _)| place.clone()).unwrap_or_default());
            continue;
        };
        // A ledger that no longer holds that row holds only newer ones, or was cut: then the instant decides.
        let from = rows.iter().position(|(place, _)| *place == last).map_or_else(|| rows.iter().position(|(place, _)| *place > last).unwrap_or(rows.len()), |at| at + 1);
        let before = out.len();
        for (place, row) in &rows[from..] {
            let once = format!("changed:{of}:{place}");
            let said = change_said(row);
            if let Some(said) = said.filter(|_| !told.contains_key(&once)) {
                out.push(Notice {
                    key: once,
                    text: format!("[settings] {key} ({name}) is being changed by {} ({}): {said}. Reason: {}. `fleet settings get {key}` says what it reads now.",
                                  row["who"].as_str().unwrap_or("nobody the ledger names"), row["ts"].as_str().unwrap_or("no time"),
                                  crate::settingends::brief(row["why"].as_str().unwrap_or("none given"))),
                    to: doors.lead.as_ref().and_then(|l| l()).filter(|l| !l.trim().is_empty()).into_iter().collect(),
                    unread: Vec::new(),
                    quiet: false,
                    with: String::new(),
                });
            } else if out.len() == before {
                heard.insert(of.clone(), place.clone());
            }
        }
        // While one row is owed, the later ones that were told keep their records.
        if out.len() > before {
            standing.push(format!("changed:{of}:"));
        }
    }
    Ok(out)
}

/// What one ledger row changes: the value, its end, or both. None: a reason renewed over the same value and end.
fn change_said(row: &Value) -> Option<String> {
    let (before, after) = (&row["change"][0], &row["change"][1]);
    // The writer has `until` as a stamp and `ended_until` as the override's own record of it, an epoch or a stamp.
    let end = |field: &str| row[field].as_f64().map(crate::clock::utc_stamp).or_else(|| (!row[field].is_null()).then(|| row[field].as_str().map_or_else(|| row[field].to_string(), str::to_owned)));
    let (until, ended) = (end("until"), end("ended_until"));
    if before == after && until.is_none() && ended.is_none() {
        return None;
    }
    let value = if before == after { "the value stays".to_owned() } else { crate::settingends::change(before, after) };
    Some(match (row["op"].as_str(), until, ended) {
        (Some("lapse"), Some(end), _) | (Some("revert"), _, Some(end)) => format!("{value}; it was set until {end}"),
        (_, Some(end), _) => format!("{value}, until {end}"),
        (_, None, Some(end)) => format!("{value} and is lasting now, its end {end} is gone"),
        (_, None, None) => value,
    })
}

/// The notice of a cap word but for its setter; `moves` says whose cap moves.
fn text(d: &Due, moves: &str) -> String {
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
        Phase::Pre => format!("[cap] {what} ends with its day {} (at {at}). {moves} To keep it, {renew}.", d.day),
        Phase::Expired => format!("[cap] {what} EXPIRED with its day {} (at {at}). {moves} To set it again, {renew}.", d.day),
    }
}

/// An account a hold or a fixed order leaves unused at its reset (the published pool's `order_walk`, publisher/holds.rs):
/// the pool's owner (`incidents.board_owners` layer:tokens, else the lead) is told once per account and cause, and again
/// only after the word on that account ended. The switch overrules nobody's word. A record that did not read keeps what
/// was told.
fn pool_waste(root: &Path, inputs: &Inputs, s: &crate::settings::Settings, doors: &Doors, told: &BTreeMap<String, f64>,
              standing: &mut Vec<String>, pending: &mut Vec<Notice>) {
    let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
    let record = crate::autoswitch::read_json(&s.path(root, "planner.pace_record"), max).ok()
        .filter(|d| d["fresh_until"].as_f64().is_some_and(|t| t >= inputs.clock.now));
    let Some(record) = record else {
        standing.push("pool-waste:".into());
        return;
    };
    let owner = crate::settings::read_doc_raw(root).ok()
        .and_then(|doc| fleetd_bones::holder::Holders::read(&doc, inputs.clock.now).named("layer:tokens").map(str::to_owned));
    for walk in record["pools"].as_array().into_iter().flatten().filter_map(|p| p.get("order_walk")) {
        let (pool, order) = (walk["pool"].as_str().unwrap_or("pool"), walk["order"].as_array());
        let prefix = |account: &str| format!("pool-waste:{pool}:{account}:");
        standing.extend(walk["ruled"].as_array().into_iter().flatten().filter_map(Value::as_str).map(prefix));
        for w in walk["waste"].as_array().into_iter().flatten() {
            let key = format!("{}{}", prefix(w["key"].as_str().unwrap_or_default()), w["cause"].as_str().unwrap_or_default());
            if told.contains_key(&key) {
                continue;
            }
            let order: Vec<&str> = order.into_iter().flatten().filter_map(Value::as_str).collect();
            let text = format!("[ACT] {pool}: {}. The order that loses least: {}. A hold or a fixed order is somebody's word, so \
                                the switch does not overrule it: lift or keep it.", w["said"].as_str().unwrap_or_default(), order.join(", "));
            let to = owner.clone().or_else(|| doors.lead.as_ref().and_then(|l| l())).filter(|l| !l.trim().is_empty());
            pending.push(Notice { key, text, to: to.into_iter().collect(), unread: Vec::new(), quiet: false, with: String::new() });
        }
    }
}

/// One message of a recipient's notices that end at the same instant, a line each; a way to keep it is said once.
fn joined(notes: &[&Notice]) -> String {
    let mut seen: Vec<Vec<&str>> = Vec::new();
    let lines: Vec<String> = notes.iter().map(|n| match n.text.split_once(" To ") {
        Some((what, how)) if seen.contains(&how.split_whitespace().take(7).collect()) => format!("- {what} Kept the same way."),
        other => {
            seen.extend(other.map(|(_, how)| how.split_whitespace().take(7).collect()));
            format!("- {}", n.text)
        }
    }).collect();
    format!("[settings] {} words or settings with one end:\n{}", notes.len(), lines.join("\n"))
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
    let max = s.number(STATE_MAX_KEY).filter(|n| n.is_finite() && *n >= 1.0 && *n <= u64::MAX as f64)
        .ok_or_else(|| format!("cap expiry notice UNKNOWN: {STATE_MAX_KEY} does not read as bytes; nothing told"))? as u64;
    let path = s.path(root, STATE_KEY);
    let mut told = load(&path, max).map_err(|why| format!("cap expiry notice UNKNOWN: its record {why}; nothing told"))?;
    let mut rec = json!({"told": [], "owed": [], "errors": []});
    let (heard, wait) = (told.heard.clone(), told.wait.clone());
    let (owed, mut standing) = due(inputs, LEAD_S);
    let fab = doors.fab.as_ref().map(|f| f.join("_global"));
    let homes: Vec<(&'static str, &Path)> = [("fleet", Some(root)), ("fab", fab.as_deref())].into_iter().filter_map(|(n, h)| Some((n, h?))).collect();
    let mut owing: Vec<Owed> = owed.iter().map(Owed::Cap).collect();
    let push = |rec: &mut Value, k: &str, v: Value| {
        if let Some(list) = rec[k].as_array_mut() {
            list.push(v);
        }
    };
    let mut keep_wait: Vec<String> = Vec::new();
    for (name, home) in &homes {
        match crate::settings::read_doc_raw(home) {
            Ok(doc) => {
                let mut all = ends(name, &doc, &inputs.clock, LEAD_S);
                match lapsed(name, home, &told, now, &mut standing) {
                    Ok(more) => all.extend(more),
                    Err(why) => {
                        standing.push(format!("timed:{name}:"));
                        keep_wait.push(format!("timed:{name}:"));
                        push(&mut rec, "errors", json!(format!("the {name} settings' lapsed timed values UNKNOWN: {why}")));
                    }
                }
                standing.extend(all.iter().map(Ends::standing));
                owing.extend(all.into_iter().filter(|e| e.at - now <= LEAD_S && !stays(e)).map(Owed::Timed));
            }
            Err(why) => {
                standing.push(format!("timed:{name}:"));
                keep_wait.push(format!("timed:{name}:"));
                push(&mut rec, "errors", json!(format!("the {name} settings' timed values UNKNOWN: {why}; none of them told")));
            }
        }
    }
    let next_end = owing.iter().map(Owed::end).filter(|t| *t > now).reduce(f64::min);
    let mut seen = std::collections::BTreeSet::new();
    owing.retain(|o| !told.told.contains_key(&o.key(now)) && seen.insert(o.key(now)));
    // The ledger is read once a home, and only when an end is due or not timed yet: it is large.
    let waits = |wait: &BTreeMap<String, (String, f64)>, o: &Owed| {
        wait.get(&o.key(now)).filter(|(mark, at)| o.end() > now && now < *at && *mark == o.mark()).is_some()
    };
    let mut ledgers: BTreeMap<&str, Rows> = BTreeMap::new();
    for (name, home) in &homes {
        use fleetd_store::settings::{catalog::Catalog, val::Value as Held};
        let catalog = if *name == "fab" { Catalog::shipped_merged_arcs().1 } else { Catalog::shipped_fleet_arc() };
        let mut keys: Vec<String> = catalog.all_key_names().into_iter()
            .filter(|k| catalog.entry(k).and_then(|e| e.get(TELL)).and_then(Held::as_str) == Some(TELL_LEAD)).collect();
        if owing.iter().any(|o| !waits(&told.wait, o)) {
            keys.extend(owing.iter().map(Owed::of).filter(|(of, _)| of == name).map(|(_, key)| key.to_owned()));
        }
        ledgers.insert(name, crate::settings::ledger_rows_many(home, &keys.iter().map(String::as_str).collect::<Vec<_>>()));
    }
    // Once one end of an instant is due, every other end of that instant goes with it.
    let mut due_now = std::collections::BTreeSet::new();
    for o in &owing {
        if !waits(&told.wait, o) {
            let set = o.set(&ledgers[o.of().0]);
            let at = o.end() - lead_of(span(&set, o.end()));
            told.wait.insert(o.key(now), (o.mark(), at));
            if at <= now {
                due_now.insert(crate::clock::instant(o.end()));
            }
        }
    }
    let mut pending: Vec<Notice> = Vec::new();
    for o in owing.iter().filter(|o| due_now.contains(&crate::clock::instant(o.end()))) {
        told.wait.insert(o.key(now), (o.mark(), now));
        pending.push(o.notice(root, inputs, &o.set(&ledgers[o.of().0]), doors));
    }
    // The clock looks again at the next of these instants: a list written over soon after its end would leave no trace of it.
    rec["next_at"] = json!(told.wait.values().map(|(_, at)| *at).filter(|t| *t > now).chain(next_end).reduce(f64::min));
    for (name, home) in homes {
        match changes(name, home, &mut told.heard, &told.told, &mut standing, doors) {
            Ok(owed) => pending.extend(owed),
            Err(why) => {
                standing.push(format!("changed:{name}:"));
                if let Some(errors) = rec["errors"].as_array_mut() {
                    errors.push(json!(format!("the {name} settings' changes the lead hears of UNKNOWN: {why}; none of them told")));
                }
            }
        }
    }
    pool_waste(root, inputs, s, doors, &told.told, &mut standing, &mut pending);
    let before = (told.told.len(), told.words.len());
    told.told.retain(|k, _| standing.iter().any(|p| k.starts_with(p.as_str())));
    told.words.retain(|k, _| standing.iter().any(|p| k.starts_with(p.as_str())));
    told.wait.retain(|k, _| owing.iter().any(|o| o.key(now) == *k) || keep_wait.iter().any(|p| k.starts_with(p.as_str())));
    let mut moved = (told.told.len(), told.words.len()) != before || told.heard != heard || told.wait != wait;
    if doors.tell.is_some() {
        let had = told.words.len();
        for n in pending.iter_mut() {
            if n.to.is_empty() && !told.words.contains_key(&n.key) {
                continue;
            }
            let (text, to) = told.words.entry(n.key.clone()).or_insert_with(|| (n.text.clone(), n.to.clone())).clone();
            (n.text, n.to) = (text, once_each(to.into_iter().chain(std::mem::take(&mut n.to)).collect()));
        }
        if told.words.len() != had {
            save(&path, &told).map_err(|why| format!("cap expiry notice: its record {why}; nothing told"))?;
        }
    }
    // What ends at one instant goes to a recipient as one message.
    let mut mail: Vec<((&String, &String), Vec<&Notice>)> = Vec::new();
    for n in &pending {
        for seat in n.to.iter().filter(|seat| !told.told.contains_key(&format!("{}:{seat}", n.key))) {
            let at = (seat, if n.with.is_empty() { &n.key } else { &n.with });
            match mail.iter_mut().find(|(k, _)| *k == at) {
                Some((_, notes)) => notes.push(n),
                None => mail.push((at, vec![n])),
            }
        }
    }
    let mut sent: BTreeMap<(String, String), Result<(), String>> = BTreeMap::new();
    if let Some(tell) = &doors.tell {
        for ((seat, at), notes) in mail {
            let got = match notes.as_slice() {
                [one] => tell(seat, &one.text, &format!("cap-expiry:{}:{seat}", one.key)),
                many => {
                    let keys = many.iter().map(|n| n.key.as_str()).collect::<Vec<_>>().join("\n");
                    tell(seat, &joined(many), &format!("cap-expiry:{at}:{}:{seat}", fleetd_infra::crypto::sha256_hex(keys.as_bytes())))
                }
            };
            sent.extend(notes.iter().map(|n| ((n.key.clone(), seat.clone()), got.clone())));
        }
    }
    for Notice { key, text: words, to, unread, quiet, with: _ } in pending {
        for seat in &unread {
            push(&mut rec, "errors", json!(format!("cap expiry notice {key}: seat {seat} record unread; lead unknown")));
        }
        let (mut took, mut incomplete) = (Vec::new(), !unread.is_empty());
        match &doors.tell {
            Some(_) => {
                for seat in &to {
                    match sent.remove(&(key.clone(), seat.clone())) {
                        None => {}
                        Some(Ok(())) => {
                            told.told.insert(format!("{key}:{seat}"), now);
                            moved = true;
                            took.push(seat.clone());
                        }
                        Some(Err(why)) => {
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
        if to.is_empty() && !quiet {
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
            told.words.remove(&key);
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
        assert_eq!(owners(&i, &by("seat-a"), &["seat-s".into(), "lead-1".into()], Some("esc".into())), ["seat-a", "lead-1", "seat-s"]);
        assert_eq!(owners(&i, &by("codex"), &[], Some("esc".into())), ["esc"]);
        assert!(owners(&i, &by("codex"), &[], None).is_empty());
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
        Doors { tell: Some(tell), ..Doors::default() }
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
            ..Doors::default()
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

    fn at(t: f64) -> String {
        crate::clock::utc_stamp(t)
    }

    fn ledger(home: &Path, key: &str, set: f64, who: &str, before: Value, after: Value) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(home.join(crate::settings::LEDGER)).unwrap();
        writeln!(f, "{}", json!({"ts": at(set), "key": key, "change": [before, after], "who": who, "why": "a test"})).unwrap();
    }

    #[test]
    fn a_retry_carries_the_first_words_though_the_counts_moved() {
        let dir = root(&["codex=20:valid_until=2026-12-07"]);
        let memo = |t: f64, n: u64| {
            std::fs::create_dir_all(dir.join(".state")).unwrap();
            std::fs::write(crate::seatlive::memo_path(&dir.join(".state"), "seat-a"), json!({"v": 1, "seat": "seat-a", "at": t, "running": n}).to_string()).unwrap();
        };
        memo(NOON, 14);
        let said: Arc<Mutex<Vec<String>>> = Arc::default();
        let heard = Arc::clone(&said);
        let d = Doors {
            tell: Some(Arc::new(move |_: &str, text: &str, _: &str| {
                let mut said = heard.lock().unwrap();
                said.push(text.to_owned());
                if said.len() < 3 { Err("room lock busy".into()) } else { Ok(()) }
            })),
            ..Doors::default()
        };
        pass(&dir, NOON, &d).unwrap();
        memo(NOON + 300.0, 2);
        pass(&dir, NOON + 300.0, &d).unwrap();
        pass(&dir, NOON + 600.0, &d).unwrap();
        pass(&dir, NOON + 900.0, &d).unwrap();
        let said = said.lock().unwrap().clone();
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].contains("RUNNING 14") && said.iter().all(|t| *t == said[0]), "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_ends_by_itself_is_told_once_before_and_once_after_one_message_an_end_and_never_once_renewed() {
        let dir = root(&["seat-a=6:valid_until=2026-12-07"]);
        let fab = dir.join("fab");
        std::fs::create_dir_all(fab.join("_global")).unwrap();
        let timed = |v: Value, until: f64| json!({"value": v, "until": until, "prior": 3, "prior_present": true});
        // Set for 9 h by a seat: one runs out, one is renewed; by a machine: its own window. With one end an hour sooner, by
        // another seat: a mode word and a value of three days ago and one of today. One written over, one ended days ago.
        let (end, late, days, word) = (NOON + 28_800.0, NOON + 32_400.0, NOON - 259_200.0, "codex=burn:until=20261207T2000Z:because=x");
        let write = |doses: Value| std::fs::write(dir.join("settings.json"), json!({
            "clock.zone": "UTC", "x.dose": 5, "x.kept": 4, "x.machine": 6, "x.over": 7, "x.old": 8, "x.two": 9, "x.today": 10,
            "x.list": ["p=1", "q=2"], "x.same": ["p=1", "q=2"],
            "capacity.mode_words": [word, "claude=hold"], "_settings_until": doses}).to_string()).unwrap();
        let mut doses = json!({"x.dose": timed(json!(5), late), "x.kept": timed(json!(4), late), "x.today": timed(json!(10), end), "x.machine": timed(json!(6), end),
                               "x.over": timed(json!(1), end), "x.old": timed(json!(8), days), "x.two": timed(json!(9), end),
                               "x.list": {"value": ["p=1", "q=2"], "until": end, "prior": ["q=2"], "prior_present": true},
                               "x.same": {"value": ["p=1", "q=2"], "until": end, "prior": ["q=2", "p=1"], "prior_present": true}});
        write(doses.clone());
        ledger(&dir, "x.dose", NOON, "seat-a", json!(3), json!(5));
        ledger(&dir, "x.kept", NOON, "seat-a", json!(3), json!(4));
        ledger(&dir, "x.machine", NOON, "a daemon", json!(3), json!(6));
        ledger(&dir, "x.today", NOON, "seat-far", json!(3), json!(10));
        ledger(&dir, "x.two", days, "seat-far", json!(3), json!(9));
        // The word that goes is seat-far's; seat-a wrote the list last, with a word that stays.
        ledger(&dir, "x.list", days, "seat-far", json!([]), json!(["p=1"]));
        ledger(&dir, "x.list", NOON, "seat-a", json!(["p=1"]), json!(["p=1", "q=2"]));
        ledger(&dir, "capacity.mode_words", days, "seat-far", json!(["claude=hold"]), json!([word, "claude=hold"]));
        std::fs::write(dir.join("seats/seat-far.json"), json!({"seat": "seat-far", "family": "codex"}).to_string()).unwrap();
        std::fs::write(fab.join("_global/settings.json"), b"{not json").unwrap();
        let log: Log = Arc::default();
        let d = Doors { fab: Some(fab.clone()), lead: Some(Arc::new(|| Some("esc".into()))), ..doors(&log) };
        let first = pass(&dir, NOON + 60.0, &d).unwrap();
        assert!(first["errors"].to_string().contains("the fab settings' timed values UNKNOWN"), "{first}");
        assert_eq!(first["next_at"], json!(late - 7_200.0), "{first}");
        std::fs::write(fab.join("_global/settings.json"), b"{}").unwrap();
        let told = |t: f64, wants: &[(&str, &[&str])]| {
            assert!(pass(&dir, t, &d).unwrap()["errors"].as_array().unwrap().is_empty());
            let got: Vec<(String, String)> = log.lock().unwrap().drain(..).map(|(to, text, _)| (to, text)).collect();
            assert_eq!(got.len(), wants.len(), "{got:?}");
            for (seat, words) in wants {
                assert!(got.iter().any(|(to, text)| to == seat && words.iter().all(|w| text.contains(w))), "{seat} {words:?}: {got:?}");
            }
            got
        };
        told(NOON + 120.0, &[("seat-far", &["codex=burn:until=20261207T2000Z:because=x counts no longer", "without it, read now: ",
            "--add 'codex=burn:until=YYYYMMDDTHHMMZ' --because TEXT", "x.two (fleet) ends by itself at 2026-12-07T20:00:00Z; then 9 falls back to 3", "x.today (fleet) ends", "x.list (fleet) ends", "drops p=1"])]);
        told(late - 7_260.0, &[]);
        told(late - 7_140.0, &[("seat-a", &["x.dose (fleet) ends by itself at 2026-12-07T21:00:00Z; then 5 falls back to 3", "x.kept (fleet) ends"])]);
        told(end + 60.0, &[("seat-far", &["x.two (fleet) ended", "x.list (fleet) ended", "x.today (fleet) ended", "capacity.mode_words (fleet) ended"])]);
        // One is renewed; the gc loop wrote the other's end into the file, with its row.
        doses["x.kept"] = timed(json!(4), late + 604_800.0);
        doses.as_object_mut().unwrap().remove("x.dose");
        write(doses);
        let lapse = json!({"ts": at(late), "op": "lapse", "key": "x.dose", "change": [5, 3], "who": "gcloop", "until": at(late)});
        let past = std::fs::read_to_string(dir.join(crate::settings::LEDGER)).unwrap();
        std::fs::write(dir.join(crate::settings::LEDGER), format!("{past}{lapse}\n")).unwrap();
        let after = told(late + 60.0, &[("seat-a", &["x.dose (fleet) ended by itself at 2026-12-07T21:00:00Z; now 5 falls back to 3"])]);
        assert!(!after[0].1.contains("x.kept"), "{after:?}");
        told(late + 360.0, &[]);

        // Fault 3: a short timed setting only in `told.wait` (never pre-told) that gc_loop lapses still fires `:expired`.
        let short_start = late + 1000.0;
        let short_end = short_start + 600.0;
        let write_one = |k: &str, v: Value, doses: Value| std::fs::write(dir.join("settings.json"), json!({
            "clock.zone": "UTC", "chat.owner_names": ["alice"], k: v, "_settings_until": doses}).to_string()).unwrap();
        write_one("x.short", json!(11), json!({"x.short": timed(json!(11), short_end)}));
        ledger(&dir, "x.short", short_start, "seat-far", json!(3), json!(11));
        told(short_start + 60.0, &[]); // 60s in (< 300s lead): only in told.wait, not told.told
        write_one("x.short", json!(3), json!({}));
        let lapse_short = json!({"ts": at(short_end), "op": "lapse", "key": "x.short", "change": [11, 3], "who": "gcloop", "until": at(short_end)});
        let past = std::fs::read_to_string(dir.join(crate::settings::LEDGER)).unwrap();
        std::fs::write(dir.join(crate::settings::LEDGER), format!("{past}{lapse_short}\n")).unwrap();
        told(short_end + 60.0, &[("seat-far", &["x.short (fleet) ended by itself", "now 11 falls back to 3"])]);

        // Fault 2: a <24h override by a registered seat (now retired) or owner (no layer:tokens holder) falls back to lead, never quiet.
        let fb_start = short_end + 1000.0;
        let fb_end = fb_start + 7_200.0;
        std::fs::write(dir.join("seats/seat-gone.json"), json!({"seat": "seat-gone", "family": "codex", "retired": true}).to_string()).unwrap();
        std::fs::write(dir.join("settings.json"), json!({
            "clock.zone": "UTC", "chat.owner_names": ["alice"], "x.gone": 12, "x.own": 13,
            "_settings_until": {"x.gone": timed(json!(12), fb_end), "x.own": timed(json!(13), fb_end)}}).to_string()).unwrap();
        ledger(&dir, "x.gone", fb_start, "seat-gone", json!(3), json!(12));
        ledger(&dir, "x.own", fb_start, "alice", json!(3), json!(13));
        told(fb_start + 4_000.0, &[("esc", &["x.gone (fleet) ends by itself", "x.own (fleet) ends by itself"])]);

        // Fault 1: unreadable fleet ledger still notifies live timed fleet settings AND preserves both fleet and fab errors.
        let err_start = fb_end + 1000.0;
        let err_end = err_start + 100_000.0;
        write_one("x.live", json!(14), json!({"x.live": timed(json!(14), err_end)}));
        let ledger_path = dir.join(crate::settings::LEDGER);
        let ledger_bak = dir.join("settings-changes.jsonl.bak");
        std::fs::rename(&ledger_path, &ledger_bak).unwrap();
        std::fs::create_dir(&ledger_path).unwrap(); // ENOTDIR/EISDIR on read even under root
        std::fs::write(fab.join("_global/settings.json"), b"{not json").unwrap();
        let rec = pass(&dir, err_end - 3600.0, &d).unwrap();
        std::fs::remove_dir(&ledger_path).unwrap();
        std::fs::rename(&ledger_bak, &ledger_path).unwrap();
        let errs = rec["errors"].as_array().unwrap();
        assert!(errs.iter().any(|e| e.as_str().unwrap_or("").contains("fleet")), "fleet error preserved: {rec}");
        assert!(errs.iter().any(|e| e.as_str().unwrap_or("").contains("fab")), "fab error preserved: {rec}");
        let live_sent: Vec<_> = log.lock().unwrap().drain(..).collect();
        assert!(live_sent.iter().any(|(to, text, _)| to == "esc" && text.contains("x.live (fleet) ends by itself")),
            "live timed fleet setting must still notify despite unreadable ledger: {live_sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: login: a sign-in list changed six times and nobody but the writer heard.
    #[test]
    fn a_change_of_a_key_that_says_so_is_told_to_the_lead_once_and_of_no_other_key() {
        use fleetd_store::settings::{catalog::Catalog, val::Value as Held};
        use fleetd_store::settings::products_write::{SetOpts, WriteResult};
        use fleetd_store::settings::products::Product;
        let (fleet, fab) = Catalog::shipped_merged_arcs();
        for catalog in [fleet, fab] {
            for key in catalog.all_key_names() {
                let tell = catalog.entry(&key).and_then(|e| e.get(TELL));
                assert!(tell.is_none() || tell.and_then(Held::as_str) == Some(TELL_LEAD), "{key}: a tell nobody reads");
            }
        }
        let dir = root(&["seat-a=6"]);
        let key = "console.worker_devices";
        let product = Product::fleet(&dir, None, Catalog::shipped_fleet());
        let set = |key: &str, words: &[&str], because: &str, until: Option<&str>| {
            let value = Held::Array(words.iter().map(|w| Held::Str((*w).into())).collect());
            let opts = SetOpts { because, until, follow_default: true, replace: true, ..SetOpts::default() };
            let wrote = product.set_key(key, value, "seat-a", &opts, &|_| Ok(()));
            assert!(matches!(wrote, WriteResult::Wrote { .. }), "{wrote:?}");
        };
        let log: Log = Arc::default();
        let refuses = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (took, down) = (Arc::clone(&log), Arc::clone(&refuses));
        let tell: fleetd_bones::bnw::Tell = Arc::new(move |to: &str, text: &str, key: &str| {
            if down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("no chat".into());
            }
            took.lock().unwrap().push((to.into(), text.into(), key.into()));
            Ok(())
        });
        let d = Doors { tell: Some(tell), lead: Some(Arc::new(|| Some("esc".into()))), ..Doors::default() };
        let start = fleetd_infra::time::now_epoch();
        let look = |days: f64| {
            for _ in 0..2 {
                let rec = pass(&dir, start + days * 86_400.0, &d).unwrap();
                assert!(refuses.load(std::sync::atomic::Ordering::SeqCst) || rec["errors"].as_array().unwrap().is_empty(), "{rec}");
            }
            let got: Vec<String> = log.lock().unwrap().drain(..).filter(|(_, text, _)| text.contains("is being changed")).map(|(to, text, _)| format!("{to} {text}")).collect();
            got
        };
        let one = |got: Vec<String>, wants: &[&str]| {
            assert_eq!(got.len(), 1, "one line for {wants:?}: {got:?}; {}", std::fs::read_to_string(dir.join(crate::settings::LEDGER)).unwrap());
            assert!(got[0].starts_with("esc [settings] console.worker_devices (fleet) is being changed by seat-a (") && wants.iter().all(|w| got[0].contains(w)), "{wants:?}: {got:?}");
        };
        set(key, &["box-1/id-1", "box-2/id-2"], "before anybody looked", None);
        assert_eq!(look(0.0), Vec::<String>::new(), "what stood before the first look is no news");
        set(key, &["box-1/id-1", "box-2/id-9"], "a new id", None);
        set("console.owner_devices", &["phone/id-3"], "another key", None);
        one(look(0.0), &["): added box-2/id-9; took out box-2/id-2. Reason: a new id."]);
        set(key, &["box-1/id-1", "box-2/id-9"], "the same words, said better", None);
        assert_eq!(look(0.0), Vec::<String>::new(), "a renewed reason changes nothing");

        // The end alone: given, moved, taken away. Nobody can be told for days, and nothing is lost of it.
        refuses.store(true, std::sync::atomic::Ordering::SeqCst);
        set(key, &["box-1/id-1"], "for the walk", Some("5d"));
        assert_eq!(look(0.0), Vec::<String>::new());
        refuses.store(false, std::sync::atomic::Ordering::SeqCst);
        one(look(3.0), &["): took out box-2/id-9, until 2", "Reason: for the walk."]);
        set(key, &["box-1/id-1"], "a longer walk", Some("9d"));
        one(look(3.0), &["): the value stays, until 2"]);
        set(key, &["box-1/id-1"], "it stays", None);
        one(look(3.0), &["): the value stays and is lasting now, its end 2", " is gone. Reason: it stays."]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
