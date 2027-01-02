//! The standing process itself: `run`, the order pool, the `Clerk` that serves each order, and the reader pick and silence machinery its landings are judged by.

use super::alone;
use super::keeper;
use super::next;
use super::shared;
use fleetd_infra::child;
use fleetd_infra::crypto;
use fleetd_infra::fabhome;
use fleetd_land::areas::Areas;
use fleetd_land::areas::Ask;
use fleetd_land::behind;
use fleetd_land::choose::FromLog;
use fleetd_land::choose::Rules;
use fleetd_land::desk;
use fleetd_land::desk::branch_of;
use fleetd_land::desk::seat_of;
use fleetd_land::desk::Asked;
use fleetd_land::desk::Desk;
use fleetd_land::desk::BY_HAND;
use fleetd_land::engine;
use fleetd_land::engine::is_own_out;
use fleetd_land::engine::Engine;
use fleetd_land::engine::Named;
use fleetd_land::engine::Order;
use fleetd_land::enter::Door;
use fleetd_land::enter::Others;
use fleetd_land::enter::TAKES_OUT;
use fleetd_land::enter_merge::Merger;
use fleetd_land::enter_merge::Repo;
use fleetd_land::far;
use fleetd_land::far::Far;
use fleetd_land::kinds::Answer;
use fleetd_land::kinds::Because;
use fleetd_land::kinds::Change;
use fleetd_land::kinds::ChangeId;
use fleetd_land::kinds::Check;
use fleetd_land::kinds::Entered;
use fleetd_land::kinds::Fault;
use fleetd_land::kinds::Landed;
use fleetd_land::kinds::Oid;
use fleetd_land::kinds::Project;
use fleetd_land::kinds::Proof;
use fleetd_land::kinds::Refusal;
use fleetd_land::kinds::TestId;
use fleetd_land::kinds::TestsBehind;
use fleetd_land::kinds::Touched;
use fleetd_land::log::Ending;
use fleetd_land::log::Entry;
use fleetd_land::log::Event;
use fleetd_land::log::Log;
use fleetd_land::log::Rows;
use fleetd_land::log::HELD;
use fleetd_land::right::To;
use fleetd_land::seams::Enter;
use fleetd_land::seams::Run;
use fleetd_land::seams::Time;
use fleetd_land::seams::Wall;
use fleetd_land::take_out;
use fleetd_land::take_out::engine_still_proving;
use fleetd_land::take_out::has_said_all;
use fleetd_land::take_out::Reach;
use fleetd_land::take_out::Trees;
use fleetd_land::take_out::BORN_RED;
use fleetd_land::take_out::BY_ROW;
use fleetd_land::take_out::GREEN_ON;
use fleetd_land::take_out::NOT_ALONE;
use fleetd_land::take_out::SAYS;
use fleetd_land::hands::Hands;
use fleetd_land::names;
use fleetd_land::names::Names;
use fleetd_land::unread_book;
use fleetd_land::heads;
use fleetd_land::lints;
use fleetd_land::project;
use fleetd_land::readers;
use fleetd_land::right;
use fleetd_land::words;
use fleetd_release::export::decide_manifest;
use fleetd_release::export::ExportManifest;
use fleetd_release::export::MANIFEST_PATH;
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;
use super::stand::*;
use super::stand_unread::{cure_split, UNREAD_AGED_MS};

/// How often a change left over from the process before is asked again after a fault, and how long after.
/// How often the changes that wait to be read first are looked at for a reader who has been silent.
pub(super) const SILENT_EVERY_MS: u64 = 60_000;

pub(super) const GIVEN_UP_MS: u64 = 600_000;

pub(super) const AGAIN_TIMES: u32 = 10;

pub(super) const AGAIN_MS: u64 = 60_000;

/// One that has passed is on main within seconds. After this long something holds the way.
pub(super) const STALL_MS: u64 = 120_000;

pub(super) const UNREAD_EVERY_MS: u64 = 3_600_000;

pub(super) fn mark(proved: bool) -> &'static str {
    if proved { "" } else { BY_HAND }
}

/// How many of a test's newest jobs its author hears of.
pub(super) const JOBS_SHOWN: usize = 6;

/// The three facts the reader pick reads off the fleet home and the seat records: where the memos are, the
/// `seats.role_traits` rows, and each seat's recorded role. Read once for a pass.
pub(super) struct Picker<'a> {
    /// Where the planner writes the memos, read once for the pass.
    pub(super) slots: PathBuf,
    /// `stopguard.slots_memo_s`, read once for the pass.
    pub(super) window_s: f64,
    pub(super) trait_rows: &'a [String],
    /// Each seat's front seat record (`fleetd-front/seats/<seat>.json`), read once for the pass: its `test` mark and
    /// its `role`. None when the record did not read.
    pub(super) seat_record: &'a (dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync),
    pub(super) home: PathBuf,
    /// What the seats and the planner say of a seat now ([hand_seat_reads]).
    pub(super) seat_now: SeatReader<'a>,
    pub(super) silent: HashSet<String>,
    /// The seats that HAVE said something of their own since their last claim ran out: asked before one that never did.
    pub(super) answered: HashSet<String>,
}

/// What the seats and the planner say of one seat now, beside what its record and its rest say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatNow {
    /// Its engine holds its turn.
    pub held: bool,
    /// Its rest lets it answer asks: a read is one.
    pub answers_only: bool,
    /// The mode of the pool it draws. None: no meter reads it.
    pub mode: Option<String>,
    /// It runs on another computer: it can open only what is on the remote, so it is not asked to read before a landing.
    pub elsewhere: bool,
}

/// (seat, family, seat record).
pub type SeatReader<'a> = Box<dyn Fn(&str, &str, Option<&serde_json::Value>) -> SeatNow + 'a>;

/// A reader for one pass over the seats of the fleet at `home`.
pub type SeatReads = fn(&Path) -> SeatReader<'static>;

pub(super) static SEAT_READS: OnceLock<SeatReads> = OnceLock::new();

/// The program that links the seats and the planner hands their word to the door, which links neither: a tie would put
/// the three one behind the other in every type check at the door. Where nobody hands it, as in the engine, the pick reads
/// what was last published ([published_reads]).
pub fn hand_seat_reads(reads: SeatReads) {
    let _ = SEAT_READS.set(reads); // fail-open-allow: the first hand stands, and there is one
}

/// What fleet last published of each seat's state, read once for the pass. It names no mode, so a meter reads as unread,
/// and no rest that answers asks. The words are fleetd-seats' state words, which the door does not link. A file that is
/// missing, unreadable or older than its own `max_age_s` says nothing of any seat.
pub(super) fn published_reads(home: &Path) -> SeatReader<'static> {
    let now = Wall.now_ms() as f64 / 1000.0;
    let seats = fleetd_infra::filecache::read_bounded(&home.join("_global/.state/rulehost/seat-facts.json"), 8 << 20)
        .ok() // fail-open-allow: a file that does not read drops nobody from the pick
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok()) // fail-open-allow: nor does one that does not parse
        .filter(|doc| doc["at"].as_f64().zip(doc["max_age_s"].as_f64()).is_some_and(|(at, max)| now - at <= max))
        .and_then(|mut doc| match doc["seats"].take() { serde_json::Value::Object(seats) => Some(seats), _ => None })
        .unwrap_or_default();
    Box::new(move |seat, _, _| {
        let word = seats.get(seat).and_then(|row| row["live"].as_str()).unwrap_or_default();
        SeatNow {
            // Its turn is held or its account refuses it, or it is at rest.
            held: matches!(word, "Cut off" | "Paused" | "Asleep"),
            answers_only: false,
            // A wall park holds it.
            mode: (word == "Parked").then(|| "WALLED".to_owned()),
            elsewhere: word == "On another computer",
        }
    })
}

impl<'a> Picker<'a> {
    /// Reads the settings and the memo directory ONCE for the pass: neither is read per candidate.
    pub(super) fn new(home: &Path, trait_rows: &'a [String],
                      seat_record: &'a (dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync)) -> Self {
        let fleet = Product::fleet(&home.join("_global"), Some(&fabhome::beside(home)), Catalog::shipped_fleet_arc());
        let window_s = next::words_of(&fleet, "stopguard.slots_memo_s").ok()
            .and_then(|w| w.first().and_then(|v| v.trim().parse::<f64>().ok()))
            .unwrap_or(MEMO_WINDOW_DEFAULT);
        let seat_now: SeatReader<'a> = SEAT_READS.get().map_or_else(|| published_reads(home) as SeatReader<'a>, |reads| reads(home));
        Self { slots: slots_dir(home), window_s, trait_rows, seat_record, home: home.to_owned(), seat_now, silent: HashSet::new(), answered: HashSet::new() }
    }

    /// Hands in the seats that ran out two asks in a row and have said nothing of their own since ([silent_twice]). The
    /// claim rows come from what the caller already read of this project's log; nothing else is read here.
    pub(super) fn with_silent(mut self, rows: &[Entry]) -> Self {
        let (silent, answered) = silent_twice(rows);
        self.silent = silent;
        self.answered = answered;
        self
    }

    /// The planner's word for `seat`, out of the memo read once.
    pub(super) fn word(&self, seat: &str) -> Option<String> {
        used_as_of_memo(&self.slots, seat, self.window_s, Wall.now_ms())
    }

    /// Whether `seat` is at work on another read: the memo's own `running` against its own `effective`. A seat on
    /// "answers only" has no building places and counts as one, so it is free while nothing runs.
    pub(super) fn at_work(&self, seat: &str) -> Option<bool> {
        let doc = read_memo(&self.slots, seat)?;
        let n = |k: &str| doc.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
        Some(n("running") >= n("effective").max(1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rule {
    Advisor,
    Pair,
}

impl Rule {
    /// The word the landing log's row names.
    pub(super) fn word(self) -> &'static str {
        match self {
            Rule::Advisor => "advisor",
            Rule::Pair => "pair",
        }
    }
}

/// Where the planner writes its free-slots memos: `_global` plus `planner.slots_dir` (`.state` when that word does not
/// read or is not a plain relative path). The planner resolves the same word against the same root
/// (`fleetd_planner::settings::Settings::path`), and the live memos are `_global/.state/stopguard-slots-SEAT.json`.
pub(super) fn slots_dir(home: &Path) -> PathBuf {
    let global = home.join("_global");
    let path = global.join(PLANNER_SETTINGS);
    let word = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()
        .and_then(|(raw, _)| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|doc| doc.get(PLANNER_SLOTS_DIR).and_then(serde_json::Value::as_str).map(str::to_owned));
    // fail-open-allow: an override that does not read, is empty, or is not a plain relative path names the shipped `.state`.
    match word.filter(|w| !w.trim().is_empty() && !w.starts_with('/') && !w.contains("..")) {
        Some(w) => global.join(w.trim()),
        None => global.join(SLOTS_DIR_DEFAULT),
    }
}

/// One seat's memo as written, whatever its version or age: the words the door reads and the numbers it reads beside
/// them. None when the file is gone or does not read.
pub(super) fn read_memo(slots: &Path, seat: &str) -> Option<serde_json::Value> {
    let path = slots.join(format!("stopguard-slots-{seat}.json"));
    // fail-open-allow: a memo that is gone or half written names no word, and the pair rule asks.
    let (raw, _) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// The planner's word for one seat, read from its free-slots memo (`stopguard-slots-SEAT.json`): "advisor", "builder"
/// or "none". None when there is no memo, its version is not the writer's, it is older than the window, or it names no
/// `used_as`: the door then asks by the pair rule as today. THE DOOR WORKS OUT NO CREDIT AND NO STRENGTH ITSELF: it
/// reads this one word and nothing else of it.
pub(super) fn used_as_of_memo(slots: &Path, seat: &str, window_s: f64, now_ms: u64) -> Option<String> {
    let doc = read_memo(slots, seat)?;
    if doc.get("v").and_then(serde_json::Value::as_i64) != Some(MEMO_VERSION) {
        return None;
    }
    let at = doc.get("at").and_then(serde_json::Value::as_f64)?;
    if !(0.0..window_s).contains(&(now_ms as f64 / 1000.0 - at)) {
        return None;
    }
    doc.get("used_as").and_then(serde_json::Value::as_str).map(str::to_owned)
}

/// Whether `seat` is one the door drops from every reader before either rule.
pub(super) fn is_no_candidate(pick: &Picker<'_>, seat: &str) -> bool {
    let rec = (pick.seat_record)(seat);
    let role = rec.as_ref().and_then(|r| r.get("role")).and_then(serde_json::Value::as_str);
    let t = fleetd_infra::role_traits::Traits::new(pick.trait_rows, seat, role);
    if !t.on(fleetd_infra::role_traits::REVIEWS) || rec.as_ref().is_some_and(|r| r.get("test").is_some()) {
        return true;
    }
    match pick.word(seat) {
        None => false,
        Some(word) => word == "none",
    }
}

/// What is said of `seat` now.
pub(super) fn seat_now(pick: &Picker<'_>, seat: &str, family: &str) -> SeatNow {
    (pick.seat_now)(seat, family, (pick.seat_record)(seat).as_ref())
}

/// An ask counts when its time ran out and its change had NO answer of anybody's — another reader read it, an ask that
/// went through, or the change going in — so that a seat whose reading was never wanted is not called silent. Any word of
/// its own brings it back at once, and the name is compared through [desk::seat_of], so a word under a seat's helper is a
/// word of the seat: a reading ([`Event::Read`], [`Event::ReadAfter`], [`Event::Reread`]), a no of it ([`words::no`] in a
/// [`Event::Beat`]), or a change landed under its name.
///
/// Read from the rows the picker's caller already has ([`Rows::only`]), which must HOLD the claims: a lifecycle reading
/// ([`heads::with_lifecycle`]) keeps `Asked`, `Landed`, `Refused`, `TakenOut` and `Through` alone, and holds no `Reading`.
/// No file, no setting and no clock of its own. Who
/// MAY read is not changed by it: with nobody else left the picker asks the silent one all the same, and the pair rule
/// and the turn among those left stand as today.
pub(super) fn silent_twice(rows: &[Entry]) -> (HashSet<String>, HashSet<String>) {
    // A claim that ran out longer ago than this is nobody's news, as in silent_asks.
    const OLD_MS: u64 = 86_400_000;
    let now = rows.last().map_or(0, |e| e.at_ms);
    // One ask of a seat: the claim's own tip, its position in `rows`, when it was, and when its time ran out.
    struct Ask {
        change: Oid,
        idx: usize,
        at: u64,
        over: Option<u64>,
    }
    let mut asks: HashMap<String, Vec<Ask>> = HashMap::new();
    // Latest log index where a change went in (Through or Landed): only answers a claim that started BEFORE that index,
    // never a post-land flagged read ask that follows the landing itself.
    let mut answered: HashMap<Oid, usize> = HashMap::new();
    // Every reading of each tip: by whose seat, and when. A claim is answered by a word of ANOTHER's by the time its
    // ask ran out; the seat's own reading is its own word, and stands in `said` alone.
    let mut reads: HashMap<Oid, Vec<(String, u64)>> = HashMap::new();
    // The tips each change was asked at, by its change: a claim is keyed on the tip, a landing on the change.
    let mut asked_at: HashMap<ChangeId, Vec<Oid>> = HashMap::new();
    // The seat's last word of its own, by the time it was: a word BEFORE its last two asks is no word since them.
    let mut said: HashMap<String, u64> = HashMap::new();
    let speak = |said: &mut HashMap<String, u64>, seat: &str, at: u64| {
        let seat = seat.to_ascii_lowercase();
        said.entry(seat).and_modify(|last| *last = (*last).max(at)).or_insert(at);
    };
    for (idx, e) in rows.iter().enumerate() {
        match &e.event {
            Event::Reading { change, by, until_ms, .. } => {
                asks.entry(seat_of(by).to_owned()).or_default().push(Ask { change: change.clone(), idx, at: e.at_ms, over: (*until_ms > e.at_ms).then_some(*until_ms) });
            }
            Event::ReadingOver { by, .. } => {
                if let Some(last) = asks.get_mut(seat_of(by)).and_then(|all| all.last_mut()) {
                    last.over = Some(last.over.unwrap_or(e.at_ms).max(e.at_ms));
                }
            }
            // A change asked for: its tip is what a claim on it is keyed on, so the tip stands by its change and its
            // LANDING answers the claim through it — never the ask alone, which every flagged read follows.
            Event::Asked(c) => {
                asked_at.entry(c.id.clone()).or_default().push(c.tip.clone());
                // An ask rewritten from a `Through` went in already: it answers every earlier claim on it there and then.
                if c.through.is_some() {
                    answered.insert(c.tip.clone(), idx);
                }
            }
            // A change that went out or was sent back answers every earlier claim on it, and a landing is a word of its
            // author's own: it stands in `said` too, or the arm below never sees it.
            _ if e.event.answers().is_some() => {
                if let Event::Landed(l) = &e.event {
                    answered.insert(l.place.commit.clone(), idx);
                    for tip in asked_at.get(&l.change).into_iter().flatten() {
                        answered.insert(tip.clone(), idx);
                    }
                    speak(&mut said, seat_of(&l.author), e.at_ms);
                }
            }
            // A word of its own: a reading of a change answers the claim on it, whoever said it, and stands in `said`.
            // The tip stands by its time, so a seat that read only AFTER an ask ran out is not cleared of that ask.
            Event::Read { tip, by, .. } | Event::ReadAfter { change: tip, by, .. } | Event::Reread { commit: tip, by, .. } => {
                reads.entry(tip.clone()).or_default().push((seat_of(by).to_ascii_lowercase(), e.at_ms));
                speak(&mut said, seat_of(by), e.at_ms);
            }
            Event::Beat { did, .. } => {
                if let Some(no) = words::no(did) {
                    speak(&mut said, seat_of(&no.by), e.at_ms);
                }
            }
            _ => {}
        }
    }
    let mut out: HashSet<String> = HashSet::new();
    let mut spoke: HashSet<String> = HashSet::new();
    for (seat, all) in asks {
        let last_two: Vec<&Ask> = all.iter().rev().take(2).collect();
        let last_word = said.get(&seat.to_ascii_lowercase()).copied();
        let spoke_since = last_two.iter().any(|a| last_word.is_some_and(|at| at >= a.at));
        // A seat that said something of its own since them is asked before one that never did, whatever its claims did.
        if spoke_since {
            spoke.insert(seat);
            continue;
        }
        // Two asks in a row, each of the last day, each ran out, and none answered by another before its time ran out.
        let answered_in_time = |seat: &str, a: &Ask| {
            answered.get(&a.change).is_some_and(|&at_idx| at_idx > a.idx)
                || a.over.is_some_and(|over| reads.get(&a.change).is_some_and(|all| all.iter().any(|(who, at)| *at <= over && !who.eq_ignore_ascii_case(seat))))
        };
        if last_two.len() == 2 && last_two.iter().all(|a| !answered_in_time(&seat, a) && now.saturating_sub(a.at) < OLD_MS && a.over.is_some_and(|at| at <= now)) {
            out.insert(seat);
        }
    }
    (out, spoke)
}

/// Why nobody is to ask `seat` for a read now, in a word. Who MAY read is not changed by it: a read it says all the same
/// counts.
pub(super) fn out_why(pick: &Picker<'_>, seat: &str, family: &str) -> Option<&'static str> {
    let rec = (pick.seat_record)(seat);
    let has = |key: &str| rec.as_ref().and_then(|r| r.get(key)).filter(|v| !v.is_null());
    if is_no_candidate(pick, seat) {
        return Some(if has("test").is_some() { "a test agent" } else if pick.word(seat).as_deref() == Some("none") { "takes no work" } else { "reviews off" });
    }
    let now = seat_now(pick, seat, family);
    // A record that names no process here: it ended, or it never began. One on another computer has its process there,
    // and one that answers at once when a word reaches it is not left out for where it stands. A name with NO record at
    // all never reaches here: the seats the picker is given come from `alone::may_read`, which keeps only a seat whose
    // own record reads and is neither retired nor archived (`is_seat_active` in rust/crates/fleetd-gates/src/land/alone.rs).
    if rec.is_some() && has("session_pid").is_none() && !now.elsewhere {
        return Some("not running");
    }
    if now.held {
        return Some("held");
    }
    // One that answers asks only rests from all else: a read is an ask (and the advisor recipe asks such a one first).
    if !now.answers_only && super::lead::resting(&pick.home, seat, Wall.now_ms() as f64 / 1000.0) {
        return Some("at rest");
    }
    (now.mode.as_deref() == Some("WALLED")).then_some("walled")
}

/// Each seat that may read the change and is not asked, with why: what is said where nobody is left.
pub(super) fn left_out(author: &str, author_fam: &str, seats: &[(String, String)], asked: &[String], pick: &Picker<'_>) -> Vec<String> {
    let mut all: Vec<String> = seats
        .iter()
        .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam))
        .filter_map(|(s, f)| {
            let why = if asked.iter().any(|a| a.eq_ignore_ascii_case(s)) { Some("asked, silent") } else { out_why(pick, s, f) };
            why.map(|why| format!("{s} {why}"))
        })
        .collect();
    all.sort();
    all.dedup();
    all
}

/// Whether the seat a claim was made of can answer now ([out_why]).
pub(super) fn reader_down(pick: &Picker<'_>, seat: &str, family: &str) -> bool {
    out_why(pick, seat, family).is_some()
}

/// Whether a claim of a reading is still running: its wait has not yet run out AND its seat can answer now.
pub(super) fn claim_runs(pick: &Picker<'_>, by: &str, family: &str, until: u64, now_ms: u64) -> bool {
    until > now_ms && !reader_down(pick, seat_of(by), family)
}

/// Why nobody was asked, and who was told.
pub(super) fn nobody_words(out: &[String], lead: Option<&str>) -> String {
    let out = if out.is_empty() { "no seat of another known family may read it".to_owned() } else { out.join(", ") };
    let told = lead.map_or_else(|| "no lead is named, so none was told".to_owned(), |lead| format!("the lead {lead} is told"));
    format!("nobody could be asked to read it ({out}); {told}")
}

/// A time on the Pacific clock.
pub(super) fn pacific(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or_default();
    fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles")
        .map_or_else(|_| format!("{} UTC", fleetd_infra::time::Zone::utc().clock_12h(secs)), |z| format!("{} PT", z.clock_12h(secs)))
}

/// What became of the ask for a change that waits to be read first.
pub(super) struct FirstAsk {
    /// For its author, under the refusal.
    pub(super) said: String,
    /// The seat to tell, and the row for it: only when it is asked now. None for the seat: nobody is left, and the row
    /// is for the lead.
    pub(super) tell: Option<(Option<String>, String)>,
}

/// Leaves out of the ask each agent that wrote a commit of the change, and its whole family: `wrote` holds the commits'
/// `Fleet-Seat` words, one a line.
pub(super) fn drop_part_authors(seats: &mut Vec<(String, String)>, wrote: &str, family: impl Fn(&str) -> Option<String>) {
    let wrote: Vec<&str> = wrote.lines().map(|s| seat_of(s.trim())).filter(|s| !s.is_empty()).collect();
    // A writer who may not read here still takes the family out.
    let families: Vec<String> = wrote.into_iter()
        .filter_map(|w| seats.iter().find(|(s, _)| w.eq_ignore_ascii_case(s)).map(|(_, f)| f.clone()).or_else(|| family(w)))
        .collect();
    seats.retain(|(_, f)| !families.iter().any(|w| fleetd_infra::seatfamily::same_eyes(w, f)));
}

pub(super) const JOB_QUERY_WALL: Duration = Duration::from_secs(2);

pub(super) const JOB_LIMIT: usize = 200;

fn test_words(command: &str) -> String {
    let found = command.split([';', '\n', '\r'])
        .flat_map(|part| part.split("&&"))
        .find(|part| part.contains("test"));
    let part = found.unwrap_or(command).trim();
    // Leading NAME=VALUE words (wall exports) are left out: the first word that is not one is where the test begins.
    let mut words = part.split_whitespace().peekable();
    while words.peek().is_some_and(|word| word.contains('=')) {
        words.next();
    }
    words.collect::<Vec<_>>().join(" ")
}

pub(crate) fn tests_on_commit(fab: &Path, store: &Path, commits: &[&str], lane: &str) -> String {
    let prefix = "tests on this commit: ";
    let mut cmd = Command::new(fab);
    // Not --compact: compact_job_doc drops `tip`, and the newest job of this commit is picked by it.
    cmd.args(["job", "list", "--limit", &JOB_LIMIT.to_string(), "--json"]).current_dir(store);
    for name in super::git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let Ok(ran) = fleetd_infra::child::bounded(&mut cmd, None, JOB_QUERY_WALL) else {
        return format!("{prefix}not known");
    };
    let Some(jobs) = ran.ok().then(|| shared::last_json(&ran.out_text())).flatten()
        .and_then(|doc| doc.get("jobs").cloned())
        .and_then(|v| v.as_array().cloned()) else {
        return format!("{prefix}not known");
    };
    let word = |j: &serde_json::Value, key: &str| j.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    // The words of a job are a list; those of a shell are its last one.
    let command = |j: &serde_json::Value| match j.get("command").and_then(serde_json::Value::as_array) {
        Some(all) => {
            let all: Vec<&str> = all.iter().filter_map(serde_json::Value::as_str).collect();
            if let ["sh" | "bash", "-c", said, ..] = all[..] { said.to_owned() } else { all.join(" ") }
        }
        None => word(j, "command"),
    };
    let exact = |j: &serde_json::Value| commits.contains(&word(j, "tip").as_str());
    let of_lane = |j: &serde_json::Value| j.pointer("/serves/lane").and_then(serde_json::Value::as_str).is_some_and(|l| !lane.is_empty() && l == lane);
    let finished = |j: &serde_json::Value| !matches!(word(j, "state").as_str(), "QUEUED" | "ACCEPTED" | "DISPATCHED" | "RUNNING");
    let newest = jobs.iter()
        .filter(|j| command(j).contains("test") && (exact(j) || of_lane(j)))
        .max_by_key(|j| (exact(j), finished(j), j.get("created_ms").and_then(serde_json::Value::as_u64).unwrap_or(0)));
    let Some(job) = newest else {
        if jobs.len() >= JOB_LIMIT {
            let back = jobs.iter().filter_map(|j| j.get("created_ms").and_then(serde_json::Value::as_u64)).min();
            return match back {
                Some(ms) => format!("{prefix}not found among the newest {JOB_LIMIT} jobs (back to {})", pacific(ms)),
                None => format!("{prefix}not found among the newest {JOB_LIMIT} jobs"),
            };
        }
        return format!("{prefix}none found in fab");
    };
    let older = if exact(job) { String::new() } else { format!("none, but on {} of this lane ", word(job, "tip").chars().take(12).collect::<String>()) };
    let said: String = test_words(&command(job)).chars().take(60).collect();
    let state = word(job, "state");
    let count = if matches!(state.as_str(), "QUEUED" | "ACCEPTED" | "DISPATCHED" | "RUNNING") {
        String::new()
    } else {
        let summary = job.get("test_summary").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty());
        let n = job.get("tests_ran").and_then(serde_json::Value::as_u64);
        match (summary, n) {
            // A run of 0 tests is not a green run: say so in words, not beside a summary that reads as a count.
            (_, Some(0)) => ", ran NO test".to_owned(),
            (Some(s), _) => format!(", {s}"),
            (None, Some(n)) => format!(", {n} test(s) ran"),
            // An ended job with no summary of its own: no count is known.
            (None, None) => ", how many tests ran is not known".to_owned(),
        }
    };
    format!("{prefix}{older}{} ({state}{count}), {said}", word(job, "job_id"))
}

/// The rows of the log that [ask_first_read] reads. Not [Log::after], which copies every row of a log of hundreds of megabytes.
pub(super) fn first_read_rows(log: &Rows, tip: &Oid) -> Vec<Entry> {
    log.only(|e| match e {
        Event::Reading { change, .. } => change == tip,
        Event::Beat { did, .. } => words::put_back(did).is_some() || words::tests_asked(did).is_some_and(|t| t.tip == *tip),
        _ => false,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn ask_first_read(rows: &[Entry], log: &Rows, change: &Change, seats: &[(String, String)], pairs: &[String],
                             pick: &Picker<'_>, lead: Option<&str>, now_ms: u64, fab: &Path, store: &Path, home: &Path) -> Result<FirstAsk, Fault> {
    let claims: Vec<(&str, &str, u64, u64)> = rows.iter()
        .filter_map(|e| match &e.event { Event::Reading { change: at, by, family, until_ms, .. } if *at == change.tip => Some((by.as_str(), family.as_str(), e.at_ms, *until_ms)), _ => None })
        .collect();
    let asked: Vec<String> = claims.iter().map(|(by, ..)| seat_of(by).to_owned()).collect();
    // By the tip and not by a count of asks, so that who is named as next is who is asked next.
    let turn = change.tip.as_str().get(..8).and_then(|h| usize::from_str_radix(h, 16).ok()).unwrap_or(0);
    // A commit that waits to be read first may be nowhere but here; after a landing main reaches every seat.
    let far = |seat: &str, family: &str| seat_now(pick, seat, family).elsewhere;
    let named = change.reader.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let found = named.and_then(|seat| seats.iter().find(|(s, _)| seat_of(s).eq_ignore_ascii_case(seat)));
    let named_out = |asked: &[String]| found.as_ref()
        .filter(|(seat, _)| !asked.iter().any(|a| a.eq_ignore_ascii_case(seat)))
        .and_then(|(seat, family)| {
            let why = out_why(pick, seat, family)
                .or_else(|| far(seat, family).then_some("on another computer, reads after a landing only"))
                .or_else(|| (!fleetd_land::readers::counts(seat, family, &change.author, &change.author_family)).then_some("a seat of your family reads after a landing only"));
            why.map(|why| (seat.as_str().to_owned(), why))
        });
    let next = |asked: &[String]| {
        let rest: Vec<(String, String)> = seats.iter().filter(|(s, f)| !asked.iter().any(|a| a.eq_ignore_ascii_case(s)) && !far(s, f)).cloned().collect();
        if named_out(asked).is_none() {
            if let Some((seat, _)) = found.filter(|(seat, _)| !asked.iter().any(|a| a.eq_ignore_ascii_case(seat))) {
                return Some(seat.clone());
            }
        }
        pick_flagged_reader(&change.author, &change.author_family, &rest, pairs, turn, false, pick).map(|(seat, _)| seat)
    };
    let then = |asked: &[String], until: u64| next(asked).map_or_else(
        || format!("nobody else is left to ask after {}", pacific(until)),
        |seat| format!("if it is silent until {}, {seat} is asked next", pacific(until)));
    if let Some((by, _family, since, until)) = claims.iter().rev().find(|(by, family, _, until)| claim_runs(pick, by, family, *until, now_ms)) {
        return Ok(FirstAsk { said: format!("asked: {by}, since {}; {}", pacific(*since), then(&asked, *until)), tell: None });
    }
    if let Some(seat) = named.filter(|name| found.is_none() && !asked.iter().any(|s| s.eq_ignore_ascii_case(name))) {
        let told = lead.map_or_else(|| "no lead is named, so none was told".to_owned(), |lead| format!("the lead {lead} is told"));
        // Why the named seat may not read this change: its record names another project, or it reads with the author's own
        // family; a name with no record is no seat here.
        let why = {
            let rec = (pick.seat_record)(seat);
            let project = rec.as_ref().and_then(|r| r.get("project")).and_then(|v| v.as_str()).map(str::to_owned);
            match project {
                Some(p) if !p.eq_ignore_ascii_case(&change.project) => format!("it is a seat of project {p}"),
                _ => match rec.as_ref().and_then(|r| r.as_object()).and_then(|o| fleetd_infra::seatfamily::reading_family(seat, o)) {
                    Some(f) if !fleetd_land::readers::is_unknown(&f) && fleetd_infra::seatfamily::same_eyes(f, &change.author_family) => "it reads with your own family".to_owned(),
                    _ => "it is no seat of this project".to_owned(),
                },
            }
        };
        // Who may read it instead: the seats of this change that count for its author, the named one out, those that can
        // answer now first, at most five.
        let mut may: Vec<(bool, String)> = seats.iter()
            .filter(|(s, f)| readers::counts(s, f, &change.author, &change.author_family) && !s.eq_ignore_ascii_case(seat))
            .map(|(s, f)| (out_why(pick, s, f).is_some(), s.clone()))
            .collect();
        may.sort();
        may.dedup_by(|a, b| a.1.eq_ignore_ascii_case(&b.1));
        let may: Vec<String> = may.into_iter().take(5).map(|(_, s)| s).collect();
        let said = if may.is_empty() {
            format!("read first: {}, {} (tip {}) by {}: no seat named {seat} may read this change ({why}); nobody is asked and the change waits; {told}",
                change.project, change.id.0, change.tip, change.author)
        } else {
            format!("read first: {}, {} (tip {}) by {}: no seat named {seat} may read this change ({why}); nobody is asked and the change waits; these may: {}; run again: fleet land enter {} --read-first --reader {}; {told}",
                change.project, change.id.0, change.tip, change.author, may.join(", "), change.tip, may[0])
        };
        return Ok(FirstAsk { said: said.clone(), tell: Some((None, said)) });
    }
    let Some(seat) = next(&asked) else {
        let mut out = left_out(&change.author, &change.author_family, seats, &asked, pick);
        out.extend(seats.iter()
            .filter(|(s, f)| fleetd_land::readers::counts(s, f, &change.author, &change.author_family) && !asked.iter().any(|a| a.eq_ignore_ascii_case(s)) && out_why(pick, s, f).is_none() && far(s, f))
            .map(|(s, _)| format!("{s} on another computer, reads after a landing only")));
        out.sort();
        let said = match named_out(&asked) {
            Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; {}", nobody_words(&out, lead)),
            None => nobody_words(&out, lead),
        };
        let row = format!("read first: {}, {} (tip {}) by {}: {said}", change.project, change.id.0, change.tip, change.author);
        return Ok(FirstAsk { said, tell: Some((None, row)) });
    };
    let family = seats.iter().find(|(s, _)| *s == seat).map_or_else(|| fleetd_land::readers::UNKNOWN.to_owned(), |(_, f)| f.clone());
    let until = now_ms.saturating_add((DEFAULT_READ_DEADLINE_S * 1000.0) as u64);
    // Enter and the silent sweep can both have picked from the same snapshot. Only the writer asks.
    let same_tip = |e: &Event| matches!(e, Event::Reading { change: at, .. } if *at == change.tip);
    if !log.append_unless(same_tip, rows.last().map_or(0, |e| e.seq), now_ms,
        Event::Reading { change: change.tip.clone(), by: seat.clone(), family, until_ms: until })? {
        let current = log.only(same_tip);
        let mut asked = Vec::new();
        let mut winner = None;
        for e in &current {
            if let Event::Reading { by, until_ms, .. } = &e.event {
                asked.push(seat_of(by).to_owned());
                winner = Some((by, e.at_ms, *until_ms));
            }
        }
        let (by, since, until) = winner.ok_or_else(|| Fault("the concurrent reading is missing from the log".into()))?;
        let said = match named_out(&asked) {
            Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; asked instead: {by}, since {}; {}", pacific(since), then(&asked, until)),
            None => format!("asked: {by}, since {}; {}", pacific(since), then(&asked, until)),
        };
        return Ok(FirstAsk { said, tell: None });
    }
    let said = match named_out(&asked) {
        Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; asked instead: {seat}, since {}; {}", pacific(now_ms), then(&[asked, vec![seat.clone()]].concat(), until)),
        None => format!("asked: {seat}, since {}; {}", pacific(now_ms), then(&[asked, vec![seat.clone()]].concat(), until)),
    };
    let put_back = rows.iter().rev().find_map(|e| if let Event::Beat { did, .. } = &e.event { words::put_back(did).filter(|(tip, _)| *tip == change.tip) } else { None });
    let put_back = put_back.map_or_else(String::new, |(_, said)| format!(" — {said}"));
    let behind = rows.iter().rev().find_map(|e| if let Event::Beat { did, .. } = &e.event { words::tests_asked(did).filter(|t| t.tip == change.tip) } else { None });
    let behind = behind.map_or_else(String::new, |t| if t.line.is_empty() {
        format!(" — the engine will ask these {} behind it", t.count)
    } else {
        format!(" — the engine will ask these {} behind it: {}", t.count, t.line)
    });
    let row = format!("read first: {}, {} (tip {}) by {} waits for your read until {} — {}",
        change.project, change.id.0, change.tip, change.author, pacific(until), look_of(home, &change.project, &change.base, &change.tip, &change.tip))
        + &format!(" (a fault found: --no WHY, which holds it; not read: --not-mine WHY){put_back}")
        + &format!(" — {}", tests_on_commit(fab, store, &[change.tip.as_str()], branch_of(&change.id))) + &behind + words::READ_HOW;
    Ok(FirstAsk { said, tell: Some((Some(seat), row)) })
}

/// The changes that wait to be read first and whose reader has been silent past its time: the next one is owed an ask.
pub(super) fn silent_asks(log: &Rows, now_ms: u64, pick: &Picker<'_>) -> Vec<Change> {
    /// A claim that ran out longer ago than this is nobody's news.
    const OLD_MS: u64 = 86_400_000;
    // The lifecycle reading does not hold the claims.
    let rows = &log.only(|e| matches!(e, Event::Reading { .. } | Event::Asked(_)) || e.answers().is_some());
    let mut until: HashMap<&Oid, u64> = HashMap::new();
    let mut reader: HashMap<&Oid, (String, String)> = HashMap::new();
    for e in rows {
        if let Event::Reading { change, by, family, until_ms, .. } = &e.event {
            until.insert(change, *until_ms);
            reader.insert(change, (seat_of(by).to_owned(), family.clone()));
        }
    }
    let mut lands = fleetd_land::lands::Lands::default();
    // Every tip that has a claim, and those of them whose time ran out. A claim is late when its wait ran out, OR its
    // reader cannot answer now: a reader that goes down after its ask costs no wait of its own.
    let claimed: HashSet<&Oid> = until.keys().copied().collect();
    // A claim is late when its wait ran out (and not longer ago than OLD_MS), OR it is still inside its wait but its
    // reader went down after its ask: then the next one who can answer is asked at once. ONE question with
    // [ask_first_read] ([claim_runs]). The chained part takes only claims STILL inside their wait, so an old expired
    // claim of a dead branch is never owed an ask again.
    let late: HashSet<&Oid> = until.iter()
        .filter(|(_, until)| **until <= now_ms && now_ms - **until < OLD_MS)
        .map(|(tip, _)| *tip)
        .chain(reader.iter().filter(|(tip, (seat, family))| until[*tip] > now_ms && reader_down(pick, seat, family)).map(|(tip, _)| *tip))
        .collect();
    lands.add(rows.iter().filter(|e| matches!(e.event, Event::Asked(_)) || e.event.answers().is_some()).cloned().collect());
    let mut held: HashSet<&Oid> = lands.held().filter(|tip| late.contains(tip)).collect();
    let waits: HashSet<&Oid> = lands.held().collect();
    let tip_of = |name: &str| rows.iter().rev().find_map(|e| match &e.event {
        Event::Asked(c) if c.through.is_none() && branch_of(&c.id) == name => Some(&c.tip),
        _ => None,
    });
    let owed_tips: Vec<&Oid> = rows.iter().filter(|e| matches!(e.event, Event::Refused { why: Refusal::ReadFirst(_), .. } if now_ms.saturating_sub(e.at_ms) < OLD_MS)).filter_map(|e| match &e.event {
        Event::Refused { change, .. } => Some(change),
        _ => None,
    }).filter_map(|change| tip_of(branch_of(change))).filter(|tip| !claimed.contains(tip) && waits.contains(tip)).collect();
    held.extend(owed_tips);
    if held.is_empty() { return Vec::new(); }
    // Only a standing no suspends replacement. Read the history of these late tips alone.
    let no = readers::standing_no(log.only(|e| match e {
        Event::Beat { did, .. } => words::no(did).is_some_and(|n| held.contains(&n.tip)),
        Event::Read { tip, .. } => held.contains(tip),
        _ => false,
    }));
    let mut out: Vec<Change> = Vec::new();
    for e in rows.iter().rev() {
        if let Event::Asked(c) = &e.event {
            if c.through.is_none() && held.contains(&c.tip) && !no(c) && !out.iter().any(|seen| seen.tip == c.tip) {
                out.push(c.clone());
            }
        }
    }
    out
}

/// Which of the changes owed an ask are due one now.
pub(super) fn silent_due<'a>(given_up: &mut HashMap<Oid, u64>, before: &HashMap<Oid, u64>, asks: &'a [Change], now_ms: u64) -> Vec<&'a Change> {
    let owed: HashSet<&Oid> = asks.iter().map(|c| &c.tip).collect();
    given_up.retain(|tip, at| owed.contains(tip) || before.get(tip) != Some(at));
    asks.iter()
        .filter(|c| !given_up.get(&c.tip).is_some_and(|at| now_ms < *at))
        .collect()
}

pub(super) fn role_trait_rows(home: &Path) -> Vec<String> {
    let fleet = Product::fleet(&home.join("_global"), Some(&fabhome::beside(home)), Catalog::shipped_fleet_arc());
    next::words_of(&fleet, fleetd_infra::role_traits::KEY).unwrap_or_default()
}

/// Picks a cross-family reader for a flagged unread landing. The planner's word comes first: for a danger of veto rank
/// 0 or 1 (deletions, migrations, money, logins) an advisor who is not at work on another read is asked. Otherwise the
/// pair rule as today: it prefers the family named for `author_fam` in `land.read.pairs` (`from=to`), then round-robins
/// across eligible seats by `turn` so one seat is never flooded. The pick never becomes a wait: it asks and moves on.
///
/// There is no second ask when the advisor does not answer by half of `land.read.deadline_s`, and none is wanted: the
/// claim the ask writes ends by itself at `until_ms`, and `lanefill.unread_readers` then starts another reader.
///
/// Before BOTH rules, a seat that cannot answer now is no candidate ([out_why]: a `test` mark, `reviews:off`, a
/// planner word of `none`, no seat record of its own, not running, held, at rest, its pool walled). No fresh memo drops
/// nothing and the pair rule asks as today. The pair rule asks one whose pool no meter reads only where its preferred
/// seats hold no other.
pub(super) fn pick_flagged_reader(author: &str, author_fam: &str, seats: &[(String, String)], pairs: &[String], turn: usize,
                                  urgent: bool, pick: &Picker<'_>) -> Option<(String, Rule)> {
    let mut eligible: Vec<(&str, &str)> = seats
        .iter()
        .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam))
        .map(|(s, f)| (s.as_str(), f.as_str()))
        .collect();
    eligible.sort_by(|a, b| a.0.cmp(b.0));
    eligible.dedup_by(|a, b| a.0.eq_ignore_ascii_case(b.0));
    eligible.retain(|(s, f)| out_why(pick, s, f).is_none());
    let silent_of = |seat: &str| pick.silent.iter().any(|one| one.eq_ignore_ascii_case(seat));
    let spoke = |seat: &str| pick.answered.iter().any(|one| one.eq_ignore_ascii_case(seat));
    eligible.retain(|(s, _)| !silent_of(s) || spoke(s));
    eligible.sort_by_key(|(s, _)| !spoke(s));
    if eligible.is_empty() {
        eligible = seats.iter()
            .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam) && out_why(pick, s, f).is_none() && silent_of(s))
            .map(|(s, f)| (s.as_str(), f.as_str()))
            .collect();
    }
    if eligible.is_empty() {
        return None;
    }
    if urgent {
        // An advisor at work on another read is asked all the same: its memo's own numbers say whether it has a place.
        let advisor = eligible.iter()
            .find(|(s, _)| pick.word(s).as_deref() == Some("advisor") && pick.at_work(s) == Some(false));
        if let Some((seat, _)) = advisor {
            return Some((seat.to_string(), Rule::Advisor));
        }
    }
    let preferred = pairs
        .iter()
        .filter_map(|p| p.split_once('='))
        .find_map(|(from, to)| fleetd_infra::seatfamily::same_eyes(from.trim(), author_fam).then(|| to.trim()))
        .filter(|t| !t.is_empty());
    if let Some(pref) = preferred {
        if eligible.iter().any(|(_, f)| fleetd_infra::seatfamily::same_eyes(f, pref)) {
            eligible.retain(|(_, f)| fleetd_infra::seatfamily::same_eyes(f, pref));
        }
    }
    let metered: Vec<&str> = eligible.iter()
        .filter(|(s, f)| seat_now(pick, s, f).mode.is_some_and(|mode| mode != "UNKNOWN"))
        .map(|(s, _)| *s)
        .collect();
    let pool = if metered.is_empty() { eligible.iter().map(|(s, _)| *s).collect() } else { metered };
    Some((pool[turn % pool.len()].to_owned(), Rule::Pair))
}

pub(super) const READERS_MAX: usize = 5;

pub(super) const READERS_BUDGET: Duration = Duration::from_secs(5);

/// How many words of one change are looked for.
pub(super) const READERS_WORDS: usize = 60;

/// How long the look of a change's own size may take before the ask says it did not measure it. One call, never a loop.
pub(super) const LOOK_AT: Duration = Duration::from_secs(5);

/// Files that hold what a program once wrote and read nothing: results kept in a repository would fill every place.
pub(super) const NO_READERS: [&str; 8] = [":!*.json", ":!*.jsonl", ":!*.log", ":!*.txt", ":!*.out", ":!*.stdout", ":!*.patch", ":!*.csv"];

/// What another repository can hold a copy of, out of a change's own diff: the setting keys (quoted, dotted) and the
/// `const`/`static` names on its changed lines, and `folder/name` of a file it adds, renames or takes out. Never the bare
/// name of a file it only touched: `next` alone stands on 40,000 lines of the other projects.
pub(super) fn words_elsewhere(diff: &str) -> Vec<String> {
    let key = |w: &str| {
        w.len() >= 8 && w.contains('.')
            && w.split('.').all(|part| part.starts_with(|c: char| c.is_ascii_lowercase()) && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
            && !matches!(w.rsplit('.').next(), Some("rs" | "py" | "md" | "json" | "jsonl" | "toml" | "sh" | "js" | "ts" | "tsx" | "css" | "html" | "txt" | "yml" | "yaml" | "lock" | "go" | "log"))
    };
    let named = |path: &str| {
        let mut parts = path.rsplitn(3, '/');
        match (parts.next(), parts.next()) {
            (Some(name), Some(folder)) => format!("{folder}/{name}"),
            _ => path.to_owned(),
        }
    };
    let (mut words, mut path) = (BTreeSet::new(), "");
    for line in diff.lines() {
        if let Some(head) = line.strip_prefix("diff --git a/") {
            path = head.rsplit(" b/").next().unwrap_or(head);
        } else if line.starts_with("new file mode") || line.starts_with("deleted file mode") {
            words.insert(named(path));
        } else if let Some(from) = line.strip_prefix("rename from ") {
            words.insert(named(from));
        } else if (line.starts_with('+') || line.starts_with('-')) && !line.starts_with("+++ ") && !line.starts_with("--- ") {
            words.extend(line.split(['"', '\'', '`']).filter(|w| key(w)).map(String::from));
            let mut said = line[1..].split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty());
            if said.any(|w| w == "const" || w == "static") {
                words.extend(said.next().filter(|w| w.len() >= 8 && w.contains('_') && !w.contains(|c: char| c.is_ascii_lowercase())).map(String::from));
            }
        }
    }
    words.into_iter().take(READERS_WORDS).collect()
}

/// A guest needs the entire object name and cannot reply by direct message.
pub(super) fn flagged_tail() -> String {
    " — guests: answer in the room, not by DM".to_owned()
}

/// Where the words of a flagged change ([words_elsewhere]) stand in the OTHER projects that land here: one `git grep` per
/// project over its trunk, one line per file, at most [READERS_MAX] in all, as `project path:line` and nothing of their
/// text. The ask waits for the look, at most [READERS_BUDGET]: with nothing found by then, or where git refuses the diff,
/// `not looked at`.
pub(super) fn readers_elsewhere(home: &Path, own: &str, landed: &Landed) -> String {
    let (rows, others) = projects_words(home).map(|rows| {
        let all = names_from(&rows);
        (rows, all.into_iter().filter(|name| name.as_str() != own).collect::<Vec<String>>())
    }).unwrap_or_else(|_| (Vec::new(), Vec::new()));
    let others: Vec<&String> = others.iter().collect();
    if others.is_empty() {
        return "none found in 0 projects".to_owned();
    }
    let started = Instant::now();
    let checkout = |name: &str| with_facts(home, |facts| right::checkout_at(facts.global, facts.fab_home, name));
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let (from, to) = (landed.place.parent.as_str(), landed.place.commit.as_str());
    // fail-open-allow: without the change's own diff there is nothing to look for, and the ask says so and goes on.
    let Ok(at) = checkout(own) else { return "not looked at".to_owned() };
    let diff = super::git::run(&at, &["diff", "--no-color", "--no-ext-diff", "-U0", "-M", from, to], READERS_BUDGET, &plain);
    if diff.code != 0 {
        return "not looked at".to_owned();
    }
    let words = words_elsewhere(&diff.out);
    if words.is_empty() {
        return "no key or file to look for".to_owned();
    }
    let needle = words.join("\n").into_bytes();
    let mut hits: Vec<String> = Vec::new();
    let mut looked = 0;
    for name in &others {
        let left = READERS_BUDGET.saturating_sub(started.elapsed());
        if left.is_zero() || hits.len() == READERS_MAX {
            break;
        }
        let Ok(root) = checkout(name) else { continue };
        let trunk = project::named(name.as_str(), &rows).map(|p| p.trunk).unwrap_or_else(|_| "HEAD".to_owned());
        let mut args = vec!["grep", "-n", "-I", "-F", "--max-count=1", "-f", "-", trunk.as_str(), "--", "."];
        args.extend(NO_READERS);
        let ran = super::git::run_input(&root, &args, left, &plain, Some(&needle));
        // fail-open-allow: a project whose git refuses, or whose trunk is not there, is one not looked at, and the ask goes on.
        if ran.code != 0 && ran.code != 1 {
            continue;
        }
        looked += 1;
        for line in ran.out.lines() {
            if hits.len() == READERS_MAX {
                break;
            }
            // `rev:path:line:text`: only the project, the path and the line go out, never the text of the hit.
            let mut parts = line.splitn(4, ':');
            let (_rev, path, at) = (parts.next(), parts.next(), parts.next());
            if let (Some(path), Some(at)) = (path, at) {
                hits.push(format!("{name} {path}:{at}"));
            }
        }
    }
    if started.elapsed() >= READERS_BUDGET && hits.is_empty() {
        return "not looked at".to_owned();
    }
    if hits.is_empty() {
        format!("none found in {looked} projects")
    } else {
        format!("{}: {}", hits.len(), hits.join(", "))
    }
}

pub(super) fn repository_of(home: &Path, name: &str) -> Option<PathBuf> {
    let named = reads(home, name).ok().and_then(|(_, s)| s.map(|s| s.repo));
    let listed = projects_words(home).ok()
        .and_then(|rows| project::named(name, &rows).ok())
        .map(|p| PathBuf::from(p.url));
    named.or(listed)
}

/// fail-open-allow: a repository that does not read, a commit that is not in it, or git that refuses says so in the ask and
/// the ask goes out with the rest of it; nothing waits on the look but [LOOK_AT].
pub(super) fn is_shipped_catalog(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|f| f.starts_with("shipped_") && f.ends_with(".json"))
}

pub(super) fn empty_not_a_switch_entry(entry: &serde_json::Value) -> Option<(String, String)> {
    let nas = entry
        .get("not_a_switch")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let kind = entry.get("type").and_then(|v| v.as_str());
    let def_label = match entry.get("default") {
        None => "(none)".to_owned(),
        Some(serde_json::Value::Null) => "null".to_owned(),
        Some(serde_json::Value::Bool(false)) => "false".to_owned(),
        Some(serde_json::Value::String(s)) if s.is_empty() => "\"\"".to_owned(),
        Some(serde_json::Value::Array(a)) if a.is_empty() => "[]".to_owned(),
        Some(serde_json::Value::Object(m)) if m.is_empty() => "{}".to_owned(),
        Some(serde_json::Value::Number(n))
            if matches!(kind, Some("int" | "number"))
                && (n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0)) =>
        {
            "0".to_owned()
        }
        Some(serde_json::Value::String(s))
            if kind == Some("choice")
                && matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "off" | "none" | "disabled" | "never" | "no"
                ) =>
        {
            format!("{s:?}")
        }
        _ => return None,
    };
    Some((def_label, nas.to_owned()))
}

pub(super) fn read_catalog_keys(repo: &Path, rev: &str, path: &str) -> serde_json::Map<String, serde_json::Value> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let shown = super::git::run(repo, &["show", &format!("{rev}:{path}")], LOOK_AT, &plain);
    if shown.code != 0 {
        return serde_json::Map::new();
    }
    serde_json::from_str::<serde_json::Value>(&shown.out)
        .ok()
        .and_then(|v| v.get("keys").and_then(|k| k.as_object()).cloned())
        .unwrap_or_default()
}

pub(super) fn collect_empty_not_a_switch_hits(
    repo: &Path,
    parents: &[&str],
    end: &str,
    catalogs: &[&str],
    hits: &mut BTreeMap<(String, String), String>,
) {
    for &path in catalogs {
        let tip_keys = read_catalog_keys(repo, end, path);
        if tip_keys.is_empty() {
            continue;
        }
        let parent_maps: Vec<_> = parents.iter().map(|p| read_catalog_keys(repo, p, path)).collect();
        for (key, value) in &tip_keys {
            let Some((def_label, nas)) = empty_not_a_switch_entry(value) else {
                continue;
            };
            if parent_maps
                .iter()
                .any(|pm| pm.get(key).and_then(empty_not_a_switch_entry).is_some())
            {
                continue;
            }
            let short_nas: String = nas.chars().take(80).collect();
            hits.insert(
                (path.to_owned(), key.clone()),
                format!("{key} (default {def_label}, not_a_switch: {short_nas:?})"),
            );
        }
    }
}

pub(super) fn format_empty_not_a_switch_note(hits: &BTreeMap<(String, String), String>) -> Option<String> {
    (!hits.is_empty()).then(|| {
        let mut by_key: BTreeMap<&str, &str> = BTreeMap::new();
        for ((_, key), line) in hits {
            by_key.insert(key.as_str(), line.as_str());
        }
        let joined: Vec<&str> = by_key.into_values().collect();
        format!(
            "empty-default not_a_switch: {} (verify whether this is a feature shipping off)",
            joined.join(", ")
        )
    })
}

/// Inspects `base..end` in `repo` for any newly added (or newly empty) catalog key carrying `not_a_switch` with an empty/falsy default (`[]`, `{}`, `""`, `0`, `false`, `null`, or off choice).
pub(super) fn empty_not_a_switch_note(repo: &Path, base: &str, end: &str) -> Option<String> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let changed = super::git::run(repo, &["diff", "--name-only", base, end], LOOK_AT, &plain);
    if changed.code != 0 {
        return None;
    }
    let catalogs: Vec<&str> = changed
        .out
        .lines()
        .map(str::trim)
        .filter(|p| is_shipped_catalog(p))
        .collect();
    if catalogs.is_empty() {
        return None;
    }
    let mut hits = BTreeMap::new();
    collect_empty_not_a_switch_hits(repo, &[base], end, &catalogs, &mut hits);
    format_empty_not_a_switch_note(&hits)
}

/// Inspects each own commit in `commits` against its own parent(s) (never `first^..last`, which pulls in unrelated
/// switches merged from `main`), joining any newly added empty-default `not_a_switch` keys that still stand at the tip.
pub(super) fn unread_empty_not_a_switch_note(repo: &Path, commits: &[&str]) -> Option<String> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let mut hits: BTreeMap<(String, String), String> = BTreeMap::new();
    for &commit in commits {
        // `-c` on a merge commit reports only paths differing from ALL parents, so a clean merge of main's catalog
        // change is skipped outright, while a conflict/evil merge still checks against every parent.
        let changed = super::git::run(
            repo,
            &["diff-tree", "--no-commit-id", "-r", "--name-only", "--root", "-c", commit],
            LOOK_AT,
            &plain,
        );
        if changed.code != 0 {
            continue;
        }
        let catalogs: Vec<&str> = changed
            .out
            .lines()
            .map(str::trim)
            .filter(|p| is_shipped_catalog(p))
            .collect();
        if catalogs.is_empty() {
            continue;
        }
        let rev = super::git::run(repo, &["rev-list", "--parents", "-n", "1", commit], LOOK_AT, &plain);
        if rev.code != 0 {
            continue;
        }
        let parents: Vec<&str> = rev.out.split_whitespace().skip(1).collect();
        collect_empty_not_a_switch_hits(repo, &parents, commit, &catalogs, &mut hits);
    }
    if !hits.is_empty() && commits.len() > 1 {
        if let Some(&last) = commits.last() {
            let paths: BTreeSet<String> = hits.keys().map(|(p, _)| p.clone()).collect();
            let tip_by_path: BTreeMap<String, serde_json::Map<String, serde_json::Value>> = paths
                .into_iter()
                .map(|p| {
                    let keys = read_catalog_keys(repo, last, &p);
                    (p, keys)
                })
                .collect();
            hits.retain(|(path, key), _| {
                tip_by_path
                    .get(path)
                    .and_then(|keys| keys.get(key))
                    .and_then(empty_not_a_switch_entry)
                    .is_some()
            });
        }
    }
    format_empty_not_a_switch_note(&hits)
}

pub(super) fn holds_both(repo: &Path, base: &Oid, end: &Oid) -> bool {
    super::git::run(repo, &["rev-list", "--no-walk", base.as_str(), end.as_str()], LOOK_AT, &[]).code == 0
}

pub(super) fn look_of(home: &Path, name: &str, base: &Oid, end: &Oid, read_target: &Oid) -> String {
    look_of_in(home, name, base, end, read_target, std::env::var_os("PATH").as_deref(), &assistant_words(home))
}

/// [`look_of`], with the PATH the program look-up reads and the assistant's words. Both halves are arguments so a test can
/// pass them without touching the process's own PATH or this host's settings (the same split
/// [`fleetd_infra::cv::which_on`] takes from [`fleetd_infra::cv::which`]).
pub(super) fn look_of_in(home: &Path, name: &str, base: &Oid, end: &Oid, read_target: &Oid, path: Option<&OsStr>, assistant: &[String]) -> String {
    let named = repository_of(home, name);
    let store = desk::store_of(home, name);
    let chosen = [named.as_deref(), Some(store.as_path())]
        .into_iter().flatten()
        .find(|repo| holds_both(repo, base, end));
    let Some(at) = chosen else {
        let where_ = match (&named, store.is_dir()) {
            (Some(p), _) => format!("{} holds no {end}", p.display()),
            (None, true) => format!("{} holds no {end}", store.display()),
            (None, false) => "no repository named".to_owned(),
        };
        return format!("look: not measured ({where_}); then say: fleet land read {read_target} WORDS");
    };
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let count = super::git::run(at, &["rev-list", "--count", "--no-merges", &format!("{base}..{end}")], LOOK_AT, &plain);
    let size = super::git::run(at, &["diff", "--shortstat", "-M", base.as_str(), end.as_str()], LOOK_AT, &plain);
    let commits = (count.code == 0).then(|| count.out.trim().to_owned()).filter(|n| !n.is_empty());
    let files = (size.code == 0).then(|| size.out.trim().to_owned()).filter(|s| !s.is_empty());
    let size = match (commits, files) {
        (Some(n), Some(s)) => format!("{n} commits, {s}"),
        _ => "size not measured".to_owned(),
    };
    let users = match assistant.first().and_then(|prog| Some((prog, fleetd_infra::assistant::find_bin(prog, path, home.parent())?))) {
        // The words are argv elements — the catalog's `words` takes any non-empty string — so each goes into the
        // shell line quoted (`pa_hint.rs` gates its own render on a charset for the same reason): a path with a
        // space still names its program, and a word carrying shell syntax stays one word, never a second command.
        // A program named under `~/` goes in as the path found: quoted, its `~` would mean itself.
        // The range is the git line's own `base..end`, not `end` alone: `pa diff SHA` reads ONE commit (its first
        // parent to itself), so on a read-first ask whose tip is many commits over `base` — or a tip that is a
        // merge of main — the clause would answer who-else-uses for a change smaller or other than the one the
        // git diff just showed. `pa diff A..B` reads the whole range ("from where the two parted").
        Some((prog, found)) => {
            let first = if prog.starts_with("~/") { found.display().to_string() } else { prog.clone() };
            let call = std::iter::once(&first).chain(&assistant[1..]).map(|w| fleetd_infra::shell::quote(w)).collect::<Vec<_>>().join(" ");
            format!("; who else uses what it changes: cd {} && {call} diff {base}..{end}", at.display())
        }
        None => String::new(),
    };
    let nas = empty_not_a_switch_note(at, base.as_str(), end.as_str())
        .map_or_else(String::new, |n| format!("; {n}"));
    format!("look: git -C {} diff {base}..{end} ({size}){users}{nas}; then say: fleet land read {read_target} WORDS", at.display())
}

/// The assistant's words as this host's settings resolve them: the same layered read the rest of the workspace takes
/// (`fleetd_infra::assistant::effective_command` over `fleetd_infra::assistant::KEY`), so an explicit `["none"]` opts
/// out and an unconfigured host has none. A settings file that does not read is no words, and the ask stays as it was.
pub(super) fn assistant_words(home: &Path) -> Vec<String> {
    let fleet = settings(home);
    let raw: Vec<String> = fleet
        .lookup(fleetd_infra::assistant::KEY, None)
        .map(|(value, _)| serde_json::from_value(fleetd_store::settings::val::to_serde(&value)))
        .transpose()
        .ok()
        .flatten()
        .and_then(|value: serde_json::Value| value.as_array().map(|words| words.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect()))
        .unwrap_or_default();
    fleetd_infra::assistant::effective_command(&raw)
}

/// The memo version the planner's writer stamps (`seatlive::MEMO_VERSION`), and the freshness window a memo reader takes
/// when `stopguard.slots_memo_s` does not read (the same 300 s the chat door's slot reader takes).
pub(super) const MEMO_VERSION: i64 = 1;

pub(super) const MEMO_WINDOW_DEFAULT: f64 = 300.0;

/// The planner's own settings file and the two words it reads out of it (`fleetd_planner::settings::{OVERRIDES}`, and
/// `planner.slots_dir`, whose shipped default is `.state`): gates does not depend on fleetd-planner, so it reads the
/// same file by its own name rather than through the planner's reader.
pub(super) const PLANNER_SETTINGS: &str = "settings.json";

pub(super) const PLANNER_SLOTS_DIR: &str = "planner.slots_dir";

pub(super) const SLOTS_DIR_DEFAULT: &str = ".state";

/// `land.read.deadline_s` when it does not read, for the minutes the landing-log row names beside the rule.
pub(super) const DEFAULT_READ_DEADLINE_S: f64 = 900.0;

pub(super) const NAMES_LOOK: Duration = Duration::from_secs(15);

/// The question for an area that is open, beside the orders.
pub(super) const AREA_ASK: &str = "area-ask.json";

pub(super) const AREA_LOOK_MS: u64 = 60_000;

/// How long the reader of an area has before the next one is asked.
pub(super) const AREA_ANSWER_MS: u64 = 2 * 3_600_000;

/// A test reaches what its own part is built from. For any other it is unknown.
pub(super) struct ByPart;

impl Reach for ByPart {
    fn reaches(&self, test: &TestId, touched: &Touched) -> Option<bool> {
        let [part, ..]: [String; 3] = test.clone().into();
        touched.parts.iter().any(|p| p.rsplit('/').next() == Some(&part)).then_some(true)
    }
}

pub(super) fn merger(store: &Path, remote: Option<String>, kept: &Kept) -> Merger {
    let trunk = kept.project.trunk.clone();
    Merger::new(Repo { store: store.join(".git"), remote, trunk, joins: kept.project.joins.clone(), name: "landing".into(), email: "landing@localhost".into(), swaps: kept.door.swaps, guard: kept.project.guard.clone() })
}

/// How long the project's command may take to say what is live.
pub(super) const LIVE_WALL: Duration = Duration::from_secs(20);

/// What a take-out's word says of the change that left: whether a commit that the project's command prints (one a line, where
/// it deploys more than one thing) has it, and not the take-out. No answer is said as such and stops nothing. Without a
/// command nothing is said.
pub(super) fn live_says(argv: &[String], store: &Path, landed: &Oid, out: &Oid) -> String {
    let Some((program, args)) = argv.split_first() else { return String::new() };
    let unknown = || " Not known whether it is live.".to_owned();
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).current_dir(store);
    let (code, said, _) = super::git::bounded(cmd, "live_at", LIVE_WALL, None);
    let lives: Result<Vec<Oid>, _> = String::from_utf8_lossy(&said).split_whitespace().map(|s| Oid::try_from(s.to_owned())).collect();
    let Some(lives) = lives.ok().filter(|l| code == 0 && !l.is_empty()) else { return unknown() };
    let has = |live: &Oid, commit: &Oid| super::git::ancestor_with(commit.as_str(), live.as_str(), |args| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(store).args(args).env_remove("GIT_DIR");
        (super::git::bounded(cmd, "git", LIVE_WALL, None).0, ())
    });
    let mut answered = true;
    for live in &lives {
        match (has(live, landed), has(live, out)) {
            (Ok(true), Ok(false)) => return format!(" It is live already (production runs {}): taking it out of main does not take it off production.", &live.as_str()[..12]),
            (Ok(_), Ok(_)) => {}
            _ => answered = false,
        }
    }
    if answered { String::new() } else { unknown() }
}

pub(super) fn run(home: &Path, name: &str) -> Result<(), Fault> {
    let mut kept = kept(home, name)?;
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let row: serde_json::Value = std::fs::read(&path).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default(); // fail-open-allow: kept() has just read it; this only tells
    if row.pointer("/door/red_flows").is_some() {
        say(&format!("{}: door.red_flows is read no more and changes nothing. Next: take it out", path.display()));
    }
    if let Some(guard) = kept.project.guard.as_mut().filter(|g| g.is_relative()) {
        *guard = with_facts(home, |facts| right::checkout(name, facts)).map_err(Fault)?.join(&*guard);
    }
    let orders = orders_of(home, name);
    std::fs::create_dir_all(&orders).map_err(io(&orders))?;
    // One that fleetd started ends with it, however that ended: the next fleetd starts its own release's.
    let keeper = std::env::var(keeper::KEEPER).ok().and_then(|pid| pid.parse::<u32>().ok());
    let stop_file = orders.join(STOP);
    let desk = Desk::new(home);
    let over = Arc::new(AtomicBool::new(false));
    let wake = (Mutex::new(false), Condvar::new());
    let pause = |for_dur: Duration| {
        let g = wake.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = wake.1.wait_timeout_while(g, for_dur, |stopped| !*stopped);
    };
    let door: Arc<OnceLock<Opened>> = Arc::default();
    let follows = Arc::new(Follows { home: home.to_owned(), name: name.to_owned(), now: Mutex::new((Arc::new(kept.clone()), String::new())) });
    let parts = {
        let (door, kept, over, follows) = (Arc::clone(&door), kept.clone(), Arc::clone(&over), Arc::clone(&follows));
        move |project: &Project, store: &Path, log: Arc<Rows>| -> Result<Arc<dyn Enter>, Fault> {
            let jobs = follows.jobs(store, &over);
            let now = Arc::clone(&jobs.project);
            let jobs: Arc<dyn Run> = Arc::new(jobs);
            let run = match kept.rooms.clone() {
                None => jobs,
                Some(mut rooms) => {
                    rooms.start.iter_mut().for_each(|word| *word = word.replace("{store}", &store.display().to_string()));
                    let git = merger(store, Some(project.url.clone()), &kept);
                    let door = Arc::clone(&door);
                    let stands = Box::new(move || door.get().is_some_and(|(door, _)| door.waiting() > 0));
                    Arc::new(Far::open(rooms, now, Arc::new(git), far::Others { run: jobs, time: Arc::new(Wall), over: Arc::clone(&over), log: Arc::clone(&log), tell: Box::new(say), stands })?)
                }
            };
            let others = Others { run: Arc::clone(&run), beside: follows.beside(store, &over), choose: Arc::new(FromLog::new(Rules::default(), log.clone())), log, time: Arc::new(Wall) };
            let made = Arc::new(Door::open(project.clone(), store, kept.door.clone(), others)?.with_keeper(super::kept_main::asked(follows.home.clone(), fabhome::beside(&follows.home), follows.name.clone())).with_forge(super::github::of(project)?)?);
            let _ = door.set((Arc::clone(&made), run)); // fail-open-allow: one process has one project, so this is the first
            Ok(made)
        }
    };
    // Whoever gives an order looks for a moment whether a process stands, and holds the log for that long.
    let (since, mut told) = (Wall.now_ms(), false);
    let (log, store, way_in) = loop {
        match desk.hold(&kept.project, &parts) {
            Err(Fault(why)) if why.contains(HELD) && Wall.now_ms() < since + LOG_HELD_MS => {
                if !std::mem::replace(&mut told, true) {
                    println!("{} waits: {why}", utc(since));
                }
                std::thread::sleep(LOOK);
            }
            Err(Fault(why)) if why.contains(HELD) => {
                let who = fleetd_infra::fs::flock_holder(&kept.log).map_or("process unknown".into(), |pid| format!("process {pid}"));
                return Err(Fault(format!("another engine stands for {name}, {who}, so this one ends and has changed nothing. Next: stop that one first: fleet-land stop {name}")));
            }
            held => break held?,
        }
    };
    let stood = orders.join(STOOD);
    std::fs::write(&stood, std::process::id().to_string()).map_err(io(&stood))?;
    // Only now: a stop that was asked while another engine stands is for that one.
    let _ = std::fs::remove_file(&stop_file); // fail-open-allow: mostly there is none
    let (door, types) = door.get().ok_or_else(|| Fault("the door did not open".into()))?;
    let git = merger(&store, None, &kept);
    let shop = follows.boxes(&store, &over);

    let ends = || over.load(Ordering::SeqCst);
    let follow = || door.follow();
    let log: &Rows = &log;
    let engine = Engine {
        conf: engine::Conf { own_tests: kept.project.tests_behind == TestsBehind::Own, scans: !kept.project.secrets.is_empty(), ..kept.engine.clone() },
        enter: &*way_in,
        follow: &follow,
        shop: &shop,
        types: &**types,
        types_wall_ms: kept.door.check_ms,
        lints: !kept.project.lints.is_empty(),
        trees: &git,
        reach: &ByPart,
        log,
        time: &Wall,
        over: &ends,
        say: &say,
    };
    let (tell, hear) = channel();
    say(&format!("stands for {name}: {} {}, built from {}", kept.project.url, kept.project.trunk, engine::built_from()));
    say(&read_first_line(&kept.project));
    runs_with(&kept.said).iter().for_each(|line| say(line));
    if let Some(off) = next::off(&settings(home), name)? {
        say(&format!("!!!! fleet land enter does not come here: {off}"));
    }
    say(&Names::read(&log.after(0, usize::MAX)?).say()[0]);
    let jobs = follows.jobs(&store, &over);
    let words = |proof: &Proof| types.words(proof).or_else(|| jobs.words(proof));
    let tries = |tip: &Oid, from: &Path| -> Result<String, Fault> {
        desk::bring(&store, from, tip)?;
        let not = |why: String| Ok(format!("tried, and nothing is known of {tip}: {why}"));
        let ask = match door.to_try(tip) {
            Ok(ask) => ask,
            Err(why) => return not(why),
        };
        let by_part = follows.now().project.types.iter().any(|word| word.contains("{part}"));
        types.spare(&ask).map_or_else(|| not("this project has no warm rooms".into()), |proof| Ok(words::say_tried(tip, &proof, by_part)))
    };
    let rooms = kept.rooms.as_ref().map(|r| r.dir.as_path());
    let unread_told: HashSet<String> = std::fs::read(orders.join("unread-told.json")).ok() // fail-open-allow: a mark lost tells once more, and the room takes its key once
        .and_then(|text| serde_json::from_slice::<HashSet<String>>(&text).ok()).unwrap_or_default();
    let clerk = Clerk { home, fab: &kept.fab, project: &kept.project, desk: &desk, parts: &parts, words: &words, log, store: &store, rooms, orders: &orders, tell, say: &say, follow: &follow, hands: Mutex::default(), seen: Mutex::default(), reds: Mutex::new(RedSaid::open(&orders)), trees: &git, out: &kept.engine.out, tries: &tries, given_up: Mutex::default(), waiting_back: Mutex::default(), unread_told: Mutex::new(unread_told) };
    let left = clerk.left_over()?;
    let pool = OrderPool::new(MAX_ORDER_WORKERS, |work| clerk.run_work(work));
    // The process before this one wrote what a job that is taken over had told it.
    let mut known: HashMap<(String, Check), usize> = HashMap::new();
    for e in log.after(0, usize::MAX).unwrap_or_default() { // fail-open-allow: this log is in memory and always reads
        match &e.event {
            Event::Answered(p) => *known.entry((p.job.clone(), p.check.clone())).or_default() += 1,
            Event::PassedBatch(b) => {
                for item in &b.tests {
                    *known.entry((b.job.clone(), Check::Test(item.test.clone()))).or_default() += 1;
                }
            }
            _ => {}
        }
    }
    shop.logged(known);
    // The object store this engine rolls up: its own project's, and no other's.
    let own = store.join(".git");
    // The land-rooms folder of this project's engine, and its landing log: what the engine's own hourly tidy takes away.
    let rooms_default = own.join("land-rooms");
    let rooms_dir = rooms.unwrap_or(&rooms_default);
    let log_path = desk::log_of(home, name);
    std::thread::scope(|s| {
        let (over, clerk, pool, wake, pause) = (&over, &clerk, &pool, &wake, &pause);
        for (path, ask) in left {
            pool.submit(s, Work::Finish(path, ask));
        }
        s.spawn(|| {
            shop.left(&|heard| {
                say(&format!("{} answers of tests that the process before this one asked", heard.len()));
                if let Err(Fault(why)) = log.append_all(Wall.now_ms(), heard.into_iter().map(Event::Answered).collect()) {
                    say(&why);
                }
            });
        });
        s.spawn(|| {
            let (mut told, mut last) = (0, None);
            while !ends() {
                pause(LOOK);
                let now: desk::Now = door.waits_on().into_iter().map(|(c, what)| (c.0, what)).collect();
                if last.as_ref() != Some(&now) {
                    let to = orders.join(desk::NOW);
                    let wrote = serde_json::to_vec(&now).map_err(std::io::Error::other).and_then(|t| shared::publish_state(&to, &t));
                    last = wrote.is_ok().then_some(now);
                }
                if Wall.now_ms().saturating_sub(told) > STALL_MS {
                    let stalls = door.stalls(STALL_MS);
                    if !stalls.is_empty() {
                        told = Wall.now_ms();
                        say(&format!("!!!! NOTHING GOES IN: {}", stalls.join("; ")));
                    }
                }
            }
        });
        s.spawn(|| {
            // What the process before this one wrote last may have been told to nobody. The room takes a word once.
            let since = Wall.now_ms().saturating_sub(TOLD_MS);
            let mut from = log.after(0, usize::MAX).map_or(0, |rows| rows.iter().rev().find(|e| e.at_ms < since).map_or(0, |e| e.seq));
            if let Err(Fault(why)) = clerk.wait_again(from, Wall.now_ms()) {
                say(&why);
            }
            while !ends() {
                match clerk.tell_outs(from) {
                    Ok(last) => from = last,
                    Err(Fault(why)) => say(&why),
                }
                pause(OUTS);
            }
        });
        s.spawn(|| {
            // One look for all that wait, by the engine's own clock for what is asked again. The take-outs wait for the same look.
            let mut told = HashSet::new();
            while !ends() {
                pause(OUTS);
                let blind = door.blind_since();
                clerk.tell_outs_that_wait(&blind, &mut told);
                if blind.is_empty() || !door.sees_again(kept.engine.again_ms) {
                    continue;
                }
                match clerk.those_that_wait() {
                    Ok(taken) => {
                        door.let_go();
                        for (path, ask) in taken {
                            pool.submit(s, Work::Finish(path, ask));
                        }
                    }
                    Err(Fault(why)) => say(&why),
                }
            }
        });
        if let Some(every_h) = kept.area_every_h {
            s.spawn(move || clerk.ask_for_readings(every_h.saturating_mul(3_600_000), over, pause));
        }
        s.spawn(|| {
            // The first words of a red, to the authors of its suspects, once for each red and each line. Its own thread:
            // reading a job's words can take a while, and what went out is never held up by it.
            let mut next_look = 0;
            while !ends() {
                if let Err(Fault(why)) = clerk.tell_red_lines() {
                    say(&why);
                }
                if Wall.now_ms() >= next_look {
                    next_look = Wall.now_ms() + SILENT_EVERY_MS;
                    if let Err(Fault(why)) = clerk.ask_silent(Wall.now_ms()) {
                        say(&why);
                    }
                }
                pause(OUTS);
            }
        });
        s.spawn(|| {
            // What is unread is counted by whoever opens the book (unread_book.rs), so the engine opens it each beat. Its
            // own thread: reading and git hold up nothing else.
            let (mut next, mut said) = (0, String::new());
            let mut next_unread = Wall.now_ms();
            while !ends() {
                if Wall.now_ms() >= next {
                    next = match count_unread(home, name, &|found, cure, line| clerk.end_cured(found, cure, line)) {
                        Ok(next) => {
                            said.clear();
                            next
                        }
                        Err(Fault(why)) => {
                            if said != why {
                                say(&format!("what is unread is not counted: {why}"));
                                said = why;
                            }
                            Wall.now_ms() + unread_book::BEAT_MS
                        }
                    };
                }
                if Wall.now_ms() >= next_unread {
                    next_unread = Wall.now_ms() + UNREAD_EVERY_MS;
                    if let Err(Fault(why)) = clerk.tell_unread() {
                        say(&format!("the findings nobody cures are not told: {why}"));
                    }
                }
                pause(OUTS);
            }
        });
        s.spawn(move || {
            while !stop_file.exists() {
                // The orders are found by name, and so is the log of whoever took this one's place: they are that one's now.
                if let Err(Fault(why)) = log.stands() {
                    say(&format!("!!!! {why}. This engine ends"));
                    break;
                }
                if keeper.is_some_and(|pid| pid != std::os::unix::process::parent_id()) {
                    say("the fleetd that kept this engine is gone. It ends, and the next fleetd starts its own");
                    break;
                }
                clerk.holds_over();
                for (path, ask) in clerk.new_orders() {
                    pool.submit(s, Work::Serve(path, ask));
                }
                std::thread::sleep(LOOK);
            }
            pool.close();
            // Only the word calls jobs off; one that ends because its log was taken leaves them to that one.
            if stop_file.exists() {
                next::stop_word();
            }
            over.store(true, Ordering::SeqCst);
            *wake.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
            wake.1.notify_all();
            say("stops: nothing new is asked, and what is asked is called off");
        });
        // Once an hour, nice, a thread of its own rolls up the object store of THIS project when its packs or loose
        // objects grew past their bound, and takes away its own old look texts and tip marks (fleetd-land rollup.rs);
        // it holds no lock the door needs. Another project's store is another engine's to roll, and this one standing
        // for `name` has no say over it.
        fleetd_land::rollup::forever(s, &own, &rooms_dir, &log_path, &kept.project.trunk, &ends, pause, &say);
        engine.run(&hear);
    });
    if let Some(jobs) = next::called_off_by_stop() {
        say(&format!("stopped: {} of its jobs called off{}{}", jobs.len(), if jobs.is_empty() { "" } else { ": " }, jobs.join(", ")));
    }
    log.stands()
}

/// What must be read first here, in plain words: the danger paths a change is flagged or held for, and what the judge adds.
pub(super) fn read_first_line(project: &Project) -> String {
    let rules: Vec<String> = project.dangers.iter().filter(|(_, at)| !at.is_empty()).map(|(d, at)| format!("{} ({} {})", d.name(), at.len(), if at.len() == 1 { "path" } else { "paths" })).collect();
    let judge = if project.judge.is_empty() { String::new() } else { " (its judge can flag more)".into() };
    if rules.is_empty() && judge.is_empty() {
        return "!!!! has NO danger rules: every change enters unread".into();
    }
    let under = if rules.is_empty() { String::new() } else { format!(" under {}", rules.join(", ")) };
    match project.dangers_mode {
        fleetd_land::kinds::DangersMode::Flag => format!("changes{under} land flagged unread: another family's reader is asked first, and the owner can veto{judge}; changes to the landing door itself always wait for a read"),
        fleetd_land::kinds::DangersMode::ReadFirst => format!("changes{under} wait for another family to read them first{judge}"),
    }
}

/// The settings the engine starts with, one line a part, so a newcomer reads which numbers are whose without a wall of JSON.
/// What does not parse says itself whole.
pub(super) fn runs_with(said: &str) -> Vec<String> {
    /// A value as a person reads it: a string without its quotes, anything else as its JSON.
    fn flat(v: &serde_json::Value) -> String {
        match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(said) else { return vec![format!("runs with: {said}")] };
    let Some(parts) = doc.as_object() else { return vec![format!("runs with: {said}")] };
    let mut lines = Vec::new();
    for (part, value) in parts {
        let Some(inner) = value.as_object() else {
            lines.push(format!("runs with: {part} {}", flat(value)));
            continue;
        };
        let mut own = String::new();
        let mut sub = Vec::new();
        for (key, v) in inner {
            if v.is_object() {
                sub.push(format!("runs with: {part}.{key} {}", flat(v)));
            } else {
                own += &format!(" {key}={}", flat(v));
            }
        }
        if !own.is_empty() {
            lines.push(format!("runs with: {part}{own}"));
        }
        lines.extend(sub);
    }
    lines
}

/// Maximum concurrent order worker threads kept warm by [`OrderPool`] (fuse, not a brake: 10k/hr holds hundreds of concurrent enters).
pub(super) const MAX_ORDER_WORKERS: usize = 1024;

/// Bounded, lazily grown pool of reusable OS worker threads scoped to a [`std::thread::Scope`].
/// Reuses warm threads across orders instead of spawning a fresh OS thread (and glibc malloc arena) per order.
pub(super) struct OrderPool<T, F> {
    pub(super) state: Mutex<PoolState<T>>,
    pub(super) wake: Condvar,
    #[cfg(test)]
    pub(super) idle_cvar: Condvar,
    pub(super) max_workers: usize,
    pub(super) run: F,
}

pub(super) struct PoolState<T> {
    pub(super) queue: VecDeque<T>,
    pub(super) idle: usize,
    pub(super) workers: usize,
    pub(super) closed: bool,
}

pub(super) struct WorkerGuard<'a, T, F>(&'a OrderPool<T, F>);

impl<T, F> Drop for WorkerGuard<'_, T, F> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.workers = state.workers.saturating_sub(1);
    }
}

impl<T: Send, F: Fn(T) + Sync> OrderPool<T, F> {
    pub(super) fn new(max_workers: usize, run: F) -> Self {
        Self {
            state: Mutex::new(PoolState { queue: VecDeque::new(), idle: 0, workers: 0, closed: false }),
            wake: Condvar::new(),
            #[cfg(test)]
            idle_cvar: Condvar::new(),
            max_workers: max_workers.max(1),
            run,
        }
    }

    pub(super) fn submit<'scope, 'env>(&'env self, scope: &'scope std::thread::Scope<'scope, 'env>, job: T)
    where
        T: 'env,
        F: 'env,
    {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.queue.push_back(job);
        let spawn = state.queue.len() > state.idle && state.workers < self.max_workers;
        if spawn {
            state.workers += 1;
        }
        drop(state);
        if spawn {
            scope.spawn(move || self.worker());
        }
        self.wake.notify_one();
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        drop(state);
        self.wake.notify_all();
    }

    pub(super) fn worker(&self) {
        let _guard = WorkerGuard(self);
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                while state.queue.is_empty() && !state.closed {
                    state.idle += 1;
                    #[cfg(test)]
                    self.idle_cvar.notify_all();
                    state = self.wake.wait(state).unwrap_or_else(PoisonError::into_inner);
                    state.idle -= 1;
                }
                match state.queue.pop_front() {
                    Some(job) => job,
                    None => return,
                }
            };
            (self.run)(job);
        }
    }
}

pub(super) enum Work {
    Finish(PathBuf, Result<Came, Fault>),
    Serve(PathBuf, Result<Came, Fault>),
}

/// An order that is served, by its file, and what it asks.
pub(super) type Taken = (PathBuf, Result<Came, Fault>);

/// The way in, and what runs its checks.
pub(super) type Opened = (Arc<Door<'static>>, Arc<dyn Run>);

/// What the first words of a red are owed: its own line, told once to the authors of its suspects. By test and the commit
/// it first ran red on.
#[derive(Default)]
pub(super) struct RedSaid {
    /// The reds of the log folded so far.
    pub(super) reader: heads::Reds,
    /// The last row it read.
    pub(super) read_to: u64,
    /// The first failed answer of each test on each commit: the job whose words a red says.
    pub(super) proofs: HashMap<(TestId, Oid), Proof>,
    /// Each change main has had but an undo, for the suspects of a red: who it names and what it touched.
    pub(super) landeds: HashMap<ChangeId, Landed>,
    /// Every landing in the order it landed, with its row's time: a landing after a red's first-red head may have moved it on.
    pub(super) moved: Vec<(u64, u64, Landed)>,
    /// The seq of each commit's landing, so the landings after a red's first-red head are known.
    pub(super) landed_at: HashMap<Oid, u64>,
    /// The lines already told: two reds of one cause are one row.
    pub(super) told: HashSet<String>,
    /// The reds this process has settled: told, wordless, or with nobody to tell.
    pub(super) done: HashSet<(TestId, Oid)>,
    /// By the head a red first ran red on: the suspects a told line has named there.
    pub(super) named: HashMap<Oid, BTreeSet<ChangeId>>,
    /// The lines of the reds that wait for the round's end, so that their jobs' words are read once.
    pub(super) held: HashMap<(TestId, Oid), heads::RedWords>,
    /// How often a red whose job words could not be read was asked again.
    pub(super) tries: HashMap<(TestId, Oid), u8>,
    /// Where the told lines and the settled reds are kept, so a start again tells nothing twice.
    pub(super) ledger: PathBuf,
    /// The marks changed since the ledger was last written.
    pub(super) dirty: bool,
}

/// The marks a start again must not lose: the lines told and the reds settled, kept beside the orders.
#[derive(Serialize, Deserialize)]
pub(super) struct RedLedger {
    pub(super) told: HashSet<String>,
    pub(super) done: HashSet<(TestId, Oid)>,
    #[serde(default)]
    pub(super) named: HashMap<Oid, BTreeSet<ChangeId>>,
}

impl RedSaid {
    /// The marks the process before this one left beside the orders; none yet is a first start, and one that cannot be
    /// read is passed over: the room takes a key once, so a mark lost tells once more there and nowhere else.
    pub(super) fn open(orders: &Path) -> Self {
        let ledger = orders.join("red-lines.json");
        let read = std::fs::read(&ledger).ok().and_then(|t| serde_json::from_slice::<RedLedger>(&t).ok()); // fail-open-allow: a mark lost tells once more, and the room takes its key once
        let mut state = Self { ledger, ..Self::default() };
        if let Some(RedLedger { told, done, named }) = read {
            state.told = told;
            state.done = done;
            state.named = named;
        }
        state
    }

    /// The marks on disk when they changed, written whole beside the orders.
    pub(super) fn flush(&mut self) -> Result<(), Fault> {
        if self.dirty {
            let text = serde_json::to_vec(&RedLedger { told: self.told.clone(), done: self.done.clone(), named: self.named.clone() }).map_err(|e| Fault(e.to_string()))?;
            shared::publish_state(&self.ledger, &text).map_err(io(&self.ledger))?;
            self.dirty = false;
        }
        Ok(())
    }
}

/// Whether this change touched the test's crate: a part ends in the test's part, or a path has it as a folder.
pub(super) fn touches_crate(l: &Landed, test: &TestId) -> bool {
    let part = test.part();
    l.touched.parts.iter().any(|p| p.rsplit('/').next() == Some(part)) || l.touched.paths.iter().any(|p| p.split('/').any(|at| at == part))
}

/// At most this many suspects a red's line names.
pub(super) const RED_NAMED: usize = 6;

/// How the suspects a red's line names were picked: its words named them, they touched its crate, or they are all it has.
#[derive(Clone, Copy)]
pub(super) enum Picked {
    Words,
    Crate,
    /// Its words name no file and none touched its crate: the names `fleet land heads` gives it are all it has.
    Suspects,
}

/// The first landing after the red's first-red head that touched the file its line names or the test's own file, with
/// the file and when it landed: main has moved on, and the red's answer comes with the next round.
pub(super) fn moved_on(state: &RedSaid, red: &heads::OpenRed, line: &str) -> Option<(Landed, String, u64)> {
    let after = *state.landed_at.get(&red.first_red)?;
    state
        .moved
        .iter()
        .filter(|(seq, ..)| *seq > after)
        .find_map(|(_, at_ms, l)| heads::moved_file(line, &red.test, l).map(|file| (l.clone(), file, *at_ms)))
}

/// Whether a suspect of the red has been taken out since it first ran red, and no head with that take-out has failed it:
/// the cause is gone, and nobody is called for it.
pub(super) fn taken_out(state: &RedSaid, red: &heads::OpenRed) -> bool {
    let Some(&after) = state.landed_at.get(&red.first_red) else { return false };
    let out = state.moved.iter().find(|(seq, _, l)| *seq > after && l.undoes.as_ref().is_some_and(|c| red.suspects.contains(c)));
    out.is_some_and(|&(out, ..)| !state.proofs.keys().any(|(t, at)| *t == red.test && state.landed_at.get(at).is_some_and(|&seq| seq >= out)))
}

/// Serves an order of the process before this one until it is answered, at most `times`. Whether the order has its answer.
/// `serve` takes the order and whether a fault in it is to be asked again instead of answered.
pub(super) fn serve_again(path: &Path, ask: &Result<Came, Fault>, times: u32, serve: &dyn Fn(Result<Came, Fault>, bool) -> bool, rest: &dyn Fn() -> bool) -> bool {
    // An order that does not read or is too old has its answer at once; no later try would change it.
    let settled = !matches!(ask, Ok(Came::Order(..) | Came::Again(_)));
    for at in 0..times {
        let last = at + 1 == times;
        let waits = path.with_extension("taken").exists();
        // Before the last try a fault is no answer: the order stays taken, and its author hears only of the last.
        if serve(ask.clone(), !last && !settled) || settled || (waits && last) {
            return true;
        }
        if !rest() {
            return true;
        }
    }
    false
}

/// The one end of an order's work: a panic is a fault like any other, and every fault names the next step.
pub(super) fn ended(work: impl FnOnce() -> Result<Said, Fault>) -> Result<Said, Fault> {
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let why = panic.downcast_ref::<String>().map(String::as_str).or_else(|| panic.downcast_ref::<&str>().copied()).unwrap_or("no words");
        Err(Fault(format!("the engine broke off: {why}")))
    });
    done.map_err(|Fault(why)| Fault(if why.contains("Next: ") || why.contains("Next, ") { why } else { format!("{why}. Next: ask the same again") }))
}

/// So many changes of one author in a row that nobody answered are told: one or two are a reader who is busy.
pub(super) const UNREAD_IN_A_ROW: usize = 3;

pub(super) const READ_TAKES_MS: u64 = 15 * 60_000;

/// How long `tell_outs` waits for the engine's one try to put an innocent change back before falling back to a notice.
pub(super) const WAIT_BACK_MS: u64 = 15 * 60 * 1000;

pub(super) struct WaitingBack {
    pub(super) change: ChangeId,
    pub(super) out: Oid,
    pub(super) guilty: String,
    /// Later landing of the same lane as `guilty`: stays out if `guilty` goes out with its lane, else put back like `stood_on`.
    pub(super) same_lane: Option<Because>,
    pub(super) seq: u64,
    pub(super) at_ms: u64,
    /// Since when it is waited for: that it went out, or that another one of the same fall was done. They go in one behind the other.
    pub(super) since_ms: u64,
}

/// Whether `change` (taken out by `out` at `out_seq`) has already been put back or re-landed in `rows`, itself. A landing
/// of some other change says nothing about it, whoever wrote it and whatever files it touched: same author and same files
/// is no proof the work came back.
pub(super) fn out_settled(rows: &[Entry], out_seq: u64, change: &ChangeId, out: &Oid) -> bool {
    rows.iter().filter(|r| r.seq > out_seq).any(|r| match &r.event {
        Event::Beat { did, .. } => words::reentered(did).is_some_and(|re| re.change == *change && re.out == *out),
        Event::Landed(l) => l.undoes.is_none() && l.change == *change,
        _ => false,
    })
}

/// Whether `change` stayed out with `guilty` after `out_seq`: `guilty` went out without an intervening
/// `lane_alone` beat and without `change` coming back (`Landed` or `reentered`) first.
pub(super) fn lane_stayed_out(rows: &[Entry], out_seq: u64, change: &ChangeId, out: &Oid, guilty: &str) -> bool {
    let mut alone = false;
    for r in rows.iter().filter(|r| r.seq > out_seq) {
        match &r.event {
            Event::Beat { did, .. } if words::lane_alone(did) == Some(guilty) => alone = true,
            Event::Beat { did, .. } if words::reentered(did).is_some_and(|re| re.change == *change && re.out == *out) => return false,
            Event::Landed(l) if l.undoes.is_none() && l.change == *change => return false,
            Event::TakenOut { change: c, .. } if c.0 == guilty => return !alone,
            _ => {}
        }
    }
    false
}

pub(super) struct Clerk<'a> {
    pub(super) home: &'a Path,
    /// The job client the project's settings name: an engine's program stands in no release folder.
    pub(super) fab: &'a Path,
    pub(super) project: &'a Project,
    pub(super) desk: &'a Desk,
    pub(super) parts: &'a desk::Parts,
    /// What the job of a red check printed.
    pub(super) words: &'a (dyn Fn(&Proof) -> Option<String> + Sync),
    pub(super) log: &'a Rows,
    pub(super) store: &'a Path,
    pub(super) rooms: Option<&'a Path>,
    pub(super) orders: &'a Path,
    pub(super) tell: Sender<Order>,
    pub(super) say: &'a (dyn Fn(&str) + Sync),
    pub(super) follow: &'a (dyn Fn() -> Result<(), Fault> + Sync),
    pub(super) hands: Mutex<Hands>,
    pub(super) given_up: Mutex<HashMap<Oid, u64>>,
    /// The signed orders this process has read, by id.
    pub(super) seen: Mutex<HashSet<String>>,
    /// The first words of each red, told once to the authors of its suspects.
    pub(super) reds: Mutex<RedSaid>,
    /// The trees that say what lines a landed change touched, for the suspects a red's line names.
    pub(super) trees: &'a dyn Trees,
    /// The row's limits on what goes out by itself, and its command that says what is live.
    pub(super) out: &'a take_out::Settings,
    /// Whether a commit of a folder builds on main as it is now, in a line for whoever asked.
    pub(super) tries: &'a (dyn Fn(&Oid, &Path) -> Result<String, Fault> + Sync),
    /// Innocent take-outs whose "went out" notice waits for the engine's one try to put them back.
    pub(super) waiting_back: Mutex<Vec<WaitingBack>>,
    pub(super) unread_told: Mutex<HashSet<String>>,
}

impl Clerk<'_> {
    pub(super) fn hands(&self) -> std::sync::MutexGuard<'_, Hands> {
        self.hands.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn holds_over(&self) {
        if let Err(Fault(why)) = self.hands().over(self.log, Wall.now_ms()) {
            (self.say)(&format!("who reads what: {why}"));
        }
    }

    /// What the process before this one took and did not answer. An order whose change has its answer in the log gets that
    /// one; a change nobody waits for any more goes in again the same way.
    pub(super) fn left_over(&self) -> Result<Vec<Taken>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let mut open = desk::open(&rows);
        let mut left = Vec::new();
        for path in self.files("taken")? {
            let ask = self.read(&path);
            if let Some(asked) = if let Ok(Came::Order(order, _)) = &ask { order.change() } else { None } {
                open.retain(|c| c.tip != asked.tip || desk::branch_of(&c.id) != asked.branch);
                // One that went out since is not on main: whoever hands it in again wants it back.
                let went = |change: &ChangeId| rows.iter().rev().find_map(|e| match &e.event {
                    Event::TakenOut { change: c, .. } => (c == change).then_some(true),
                    Event::Landed(l) => (l.change == *change).then_some(false),
                    _ => None,
                });
                if let Some((change, entered)) = desk::answered(&rows, asked).filter(|(c, _)| went(&c.id) != Some(true)) {
                    if let Entered::Landed(l) = &entered {
                        self.landed(&change, &l.place.commit);
                    }
                    let also = self.desk.batch_reds(&change, &entered);
                    let (done, mut lines) = words::say(self.project, &change, &entered, desk::took_ms(&rows, &change, Wall.now_ms()), self.words, &also);
                    lines.extend(self.guest(&change, &entered)?);
                    lines.extend(self.desk.beside(&change, done)?);
                    if let Entered::Landed(l) = &entered {
                        lines.extend(self.landed_warnings(&change, l));
                        if l.change == change.id && l.undoes.is_none() {
                            lines.extend(private_names(self.home, self.store, l, &|| with_facts(self.home, |facts| right::checkout(&self.project.name, facts))));
                        }
                    }
                    self.answer(&path, Said { done, lines }, whose(&ask));
                    continue;
                }
                if desk::replaced(&rows, asked) {
                    self.answer(&path, Said { done: false, lines: vec![words::say_replaced(asked)] }, whose(&ask));
                    continue;
                }
                (self.say)(&format!("goes on: {} ({}) of {}", asked.branch, asked.tip, asked.author));
            }
            left.push((path, ask));
        }
        // One that was read a moment before the process ended. An older one has been left by its author since.
        let since = Wall.now_ms().saturating_sub(PATIENCE.as_millis() as u64);
        open.extend(desk::read_since(&rows).into_iter().filter(|(read, _)| *read >= since).map(|(_, c)| c));
        left.extend(open.into_iter().map(|c| self.again(c)));
        Ok(left)
    }

    /// The changes that wait only for the push check to read who can see the remote, to go in again.
    pub(super) fn those_that_wait(&self) -> Result<Vec<Taken>, Fault> {
        Ok(desk::blind(&self.log.after(0, usize::MAX)?).into_iter().map(|c| self.again(c)).collect())
    }

    /// Whoever leads the land hears once of each take-out that waits: main keeps the mistake meanwhile.
    pub(super) fn tell_outs_that_wait(&self, blind: &BTreeMap<ChangeId, u64>, told: &mut HashSet<ChangeId>) {
        for (id, _) in blind.iter().filter(|(id, _)| id.0.starts_with(TAKES_OUT)) {
            if told.insert(id.clone()) {
                let line = format!("!!!! MAIN KEEPS A MISTAKE: {} {}the push check cannot read who can see the remote. It goes out by itself as soon as that reads again. Next: look at `gh auth status` on the computer of the landing process", id.0, words::BLIND);
                self.tell_lead(format!("out-waits-{}", &crypto::sha256_hex(id.0.as_bytes())[..12]), &line);
            }
        }
    }

    /// A change that goes in again without an order.
    pub(super) fn again(&self, c: Change) -> Taken {
        (self.say)(&format!("again: {} ({}) of {}", c.id.0, c.tip, c.author));
        let asked = Asked::again(c, self.store.to_owned());
        (self.orders.join(format!("again-{}", asked.tip)), Ok(Came::Again(asked)))
    }

    /// What an author hears whose family no record names, of who reads his change.
    pub(super) fn guest(&self, change: &Change, entered: &Entered) -> Result<Option<String>, Fault> {
        self.desk.guest(self.project, change, entered, &|| with_facts(self.home, |facts| super::alone::may_read(self.project, facts)), Wall.now_ms())
    }

    /// The one reader of a change that waits to be read first, asked and told. What its author is told of it, or None:
    /// it does not wait, or no record names the author's family, and then [Self::guest] names who may.
    pub(super) fn read_first(&self, change: &Change, entered: &Entered) -> Result<Option<String>, Fault> {
        if !matches!(entered, Entered::Refused(Refusal::ReadFirst(_))) || fleetd_land::readers::is_unknown(&change.author_family) {
            return Ok(None);
        }
        // An explicit re-entry always tries again, even inside the silent sweep's backoff.
        self.ask_reader(change, Wall.now_ms()).map(Some)
    }

    pub(super) fn ask_reader(&self, change: &Change, now_ms: u64) -> Result<String, Fault> {
        let global = self.home.join("_global");
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&global, seat);
        let fab = Product::fab(&fabhome::beside(self.home), Some(&global), Catalog::shipped_fab());
        let pairs = next::words_of(&fab, "land.read.pairs").unwrap_or_default();
        let mut seats = with_facts(self.home, |facts| alone::may_read(self.project, facts))?;
        // fail-open-allow: commits that do not read name no second author, and the author's own family is out anyway
        let said = super::git::run(&desk::store_of(self.home, &self.project.name), &["log", "--no-merges", "--format=%(trailers:key=Fleet-Seat,valueonly,separator=%x0A)",
            change.tip.as_str(), "--not", change.base.as_str()], PREVIEW_LOOK, &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
        with_facts(self.home, |facts| drop_part_authors(&mut seats, if said.ok() { &said.out } else { "" }, |w| right::family_of(w, facts)));
        let trait_rows = role_trait_rows(self.home);
        let claims = self.log.only(|e| matches!(e, Event::Reading { .. } | Event::ReadingOver { .. } | Event::Read { .. }
            | Event::ReadAfter { .. } | Event::Reread { .. } | Event::Asked(_) | Event::Landed(_))
            || matches!(e, Event::Beat { did, .. } if words::no(did).is_some())
            || e.answers().is_some());
        let pick = Picker::new(self.home, &trait_rows, seat_role).with_silent(&claims);
        let lead = self.lead();
        let rows = first_read_rows(self.log, &change.tip);
        let store_path = desk::store_of(self.home, &self.project.name);
        let ask = ask_first_read(&rows, self.log, change, &seats, &pairs, &pick, lead.as_deref(), now_ms,
            self.fab, &store_path, self.home)?;
        if let Some((seat, row)) = ask.tell {
            let tip = &change.tip.as_str()[..12];
            match seat {
                Some(seat) => {
                    let name = format!("read-first-{tip}-{seat}");
                    self.tell_seat(seat, name, &row);
                }
                None => {
                    // Claim the notice before sending it. Neither the pick nor delivery holds this lock.
                    let mut given_up = self.given_up.lock().unwrap_or_else(PoisonError::into_inner);
                    let next = now_ms.saturating_add(GIVEN_UP_MS);
                    let due = given_up.get(&change.tip).copied().unwrap_or_default().max(next);
                    let first = given_up.insert(change.tip.clone(), due).is_none();
                    drop(given_up);
                    if first { self.tell_lead(format!("read-first-none-{tip}"), &row); }
                }
            }
        }
        Ok(ask.said)
    }

    pub(super) fn ask_silent(&self, now_ms: u64) -> Result<(), Fault> {
        // A refusal recorded while we read the log must not be cleared by an older sweep.
        let before = self.given_up.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let trait_rows = role_trait_rows(self.home);
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&self.home.join("_global"), seat);
        let pick = Picker::new(self.home, &trait_rows, seat_role);
        let asks = silent_asks(self.log, now_ms, &pick);
        let due = {
            let mut given_up = self.given_up.lock().unwrap_or_else(PoisonError::into_inner);
            silent_due(&mut given_up, &before, &asks, now_ms)
        };
        for change in due {
            self.ask_reader(change, now_ms)?;
        }
        Ok(())
    }

    pub(super) fn tell_unread(&self) -> Result<(), Fault> {
        let now = Wall.now_ms();
        let Some(s) = super::stand_unread::reads(self.home, &self.project.name)?.1 else { return Ok(()) };
        let book = unread_book::Book::open(&s, &desk::log_of(self.home, &self.project.name), &self.project.name, now)?;
        let cured: HashSet<String> = book.cured().into_iter().map(|(f, ..)| f.change.id.as_str().to_owned()).collect();
        let found: Vec<_> = book.found().into_iter().filter(|f| !cured.contains(f.change.id.as_str())).collect();
        let (_, nobody, why) = cure_split(&found, self.home);
        if let Some(why) = why {
            (self.say)(&why);
            return Ok(());
        }
        let aged: Vec<&unread_book::Found> = nobody.iter().filter(|f| now.saturating_sub(f.at_ms) >= UNREAD_AGED_MS).copied().collect();
        if aged.is_empty() {
            return Ok(());
        }
        let mut told = self.unread_told.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh: Vec<&unread_book::Found> = aged.into_iter().filter(|f| !told.contains(f.change.id.as_str())).collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = fresh.iter().map(|f| {
            let commits = f.change.commits.iter().map(|o| &o.as_str()[..12]).collect::<Vec<_>>().join(" ");
            format!("{} by {}, {} h ago, commits {}", &f.change.id.as_str()[..12], f.by, (now.saturating_sub(f.at_ms)) / 3_600_000, commits)
        }).collect();
        let line = format!("{} findings older than 4 h and nobody cures them yet: {}. Two ways on: an open row or lane that names the commit, or `fleet land unread fix CHANGE COMMIT WHY`", names.len(), names.join("; "));
        // Keyed on the sorted change ids in this row (not the age in hours), so a lost ledger keeps the same room key.
        let mut ids: Vec<&str> = fresh.iter().map(|f| f.change.id.as_str()).collect();
        ids.sort_unstable();
        let name = format!("unread-nobody-{}", &crypto::sha256_hex(ids.join(";").as_bytes())[..12]);
        // Persist before mutating in-memory `told` so a transient write error does not suppress retries, and before
        // `tell_lead` so a start again never tells the same finding twice.
        let mut next_told = told.clone();
        for f in &fresh {
            next_told.insert(f.change.id.as_str().to_owned());
        }
        let text = serde_json::to_vec(&next_told).map_err(|e| Fault(e.to_string()))?;
        shared::publish_state(&self.orders.join("unread-told.json"), &text).map_err(io(&self.orders))?;
        *told = next_told;
        self.tell_lead(name, &line);
        Ok(())
    }

    /// The change of this commit, if it was refused only for want of a reader and has been read since.
    pub(super) fn read_since(&self, tip: &str) -> Result<Option<Change>, Fault> {
        self.desk.read_since(&self.project.name, tip)
    }

    pub(super) fn run_work(&self, work: Work) {
        match work {
            Work::Finish(path, ask) => self.finish(&path, ask),
            Work::Serve(path, ask) => {
                self.serve(&path, ask, false);
            }
        }
    }

    pub(super) fn read(&self, path: &Path) -> Result<Came, Fault> {
        let text = std::fs::read(path).map_err(io(path))?; // fail-open-allow: the error goes out with its path
        match serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))? {
            Paper::Signed { signed, sig } => came(proven(self.home, &signed, &sig)?, Wall.now_ms(), &self.seen),
            Paper::Hand(ask) => Ok(Came::Order(ask, false)),
        }
    }

    pub(super) fn files(&self, kind: &str) -> Result<Vec<PathBuf>, Fault> {
        let listed = std::fs::read_dir(self.orders).map_err(io(self.orders))?;
        let mut found: Vec<PathBuf> = listed.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == kind)).collect();
        found.sort();
        Ok(found)
    }

    /// Every order is taken once: its file gets the name of one that is served. One this process never answered is asked by
    /// its author again, and the desk answers it from the log.
    pub(super) fn new_orders(&self) -> Vec<Taken> {
        let found = self.files("order").unwrap_or_else(|Fault(why)| {
            (self.say)(&format!("no order can be read: {why}"));
            Vec::new()
        });
        found
            .into_iter()
            .filter_map(|path| {
                let taken = path.with_extension("taken");
                std::fs::rename(&path, &taken).ok()?; // fail-open-allow: not taken is asked again in the next look
                let ask = self.read(&taken);
                Some((path, ask))
            })
            .collect()
    }

    /// Serves an order of the process before this one. Nobody may wait for it any more, so where a fault keeps its change from
    /// its answer it is asked again, and not left to a person.
    pub(super) fn finish(&self, path: &Path, ask: Result<Came, Fault>) {
        let rest = || {
            let until = Wall.now_ms() + AGAIN_MS;
            while Wall.now_ms() < until {
                if self.orders.join(STOP).exists() {
                    return false;
                }
                std::thread::sleep(LOOK);
            }
            true
        };
        if !serve_again(path, &ask, AGAIN_TIMES, &|ask, retry| self.serve(path, ask, retry), &rest) {
            (self.say)(&format!("!!!! {} still has no answer: enter it again", path.display()));
        }
    }

    /// Whether it has its answer; a refusal is one, a fault is none.
    /// With `retry` a fault is no answer: the order stays taken and the caller asks again.
    pub(super) fn serve(&self, path: &Path, ask: Result<Came, Fault>, retry: bool) -> bool {
        let since = Wall.now_ms();
        let tip = match &ask {
            Ok(Came::Order(Asks::Read { tip, .. }, _)) => Some(tip.clone()),
            Ok(Came::Order(order, _)) => order.change().map(|asked| asked.tip.to_string()),
            _ => None,
        };
        let to = whose(&ask);
        let change = match &ask {
            Ok(Came::Order(order, _)) => order.change().cloned(),
            Ok(Came::Again(asked)) => Some(asked.clone()),
            _ => None,
        };
        let again = matches!(ask, Ok(Came::Again(_)));
        let done = ended(|| ask.and_then(|ask| match ask {
            Came::Expired(_, why) => Err(Fault(why)),
            Came::Again(asked) => self.enter(asked, true),
            Came::Order(Asks::Enter { asked, .. }, _) if asked.request.is_some() => Err(Fault("a request is asked for by fleet land enter --request alone".into())),
            Came::Order(Asks::Enter { project, mut asked }, proved) if project == self.project.name => {
                if !rehearsal(self.home, self.project) {
                    judged(To::Land, self.home, self.project, &asked.author, &asked.from)?;
                }
                asked.author.push_str(mark(proved));
                self.enter(asked, false)
            }
            // Who may ask for it, and whose it is, the front found out before it signed.
            Came::Order(Asks::Request { project, asked, asker }, true) if project == self.project.name => {
                self.may(if asker { To::Asks } else { To::Land }, asked.by())?;
                if asker && asked.because.is_some() {
                    return Err(Fault(next::ASKS_NO_BECAUSE.into()));
                }
                self.enter(Asked { from: self.project.url.clone().into(), ..asked }, false)
            }
            Came::Order(Asks::Request { .. }, false) => Err(Fault("a request is asked for by fleet land enter --request alone".into())),
            Came::Order(Asks::Read { project, tip, mut by, said, why }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let had_words = why.is_some();
                let (mut lines, on_main) = self.desk.read(self.project, &tip, &by, &family, &Wall, (said, why))?;
                if !on_main {
                    if let Some(change) = self.read_since(&tip)? {
                        match self.desk.standing_no(self.project, &change, self.parts)? {
                            Some(no) => {
                                lines.push(format!("read booked; the no of {} on {} still stands: a seat of a third family lifts it", no.by, &no.tip.as_str()[..12]));
                                if !had_words {
                                    lines.push(format!("it carried no words, so it does not lift that no. Next: fleet land read {} '{}WHY'", tip, fleetd_land::words::NO_IS_WRONG));
                                }
                            }
                            None => lines.push("it was refused only for want of this, and goes in by itself now".into()),
                        }
                    }
                }
                Ok(Said { done: true, lines })
            }
            Came::Order(Asks::No { project, tip, mut by, why, hand }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (lines, done) = self.desk.no(self.project, &tip, &by, &why, hand.as_deref(), &family, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::NotMine { project, tip, mut by, why }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (lines, done) = self.desk.not_mine(self.project, &tip, &by, &why, &family, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::Hand { project, tip, mut by }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let (lines, done) = self.desk.hand(self.project, &tip, &by, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::Retract { project, tip, mut by, why }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (lines, done) = self.desk.retract(self.project, &tip, &by, &why, &family, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::Reread { project, area, commit, mut by }, proved) if project == self.project.name => {
                if proved {
                    self.may(To::Land, &by)?;
                }
                by.push_str(mark(proved));
                let (area, commit) = area_at(&self.log.after(0, usize::MAX)?, &area, &commit)?;
                let line = format!("{by} has read {area} whole at {commit}");
                self.log.append(since, Event::Reread { area, commit, by })?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Undo(u), proved) if u.project == self.project.name => {
                self.undo(u, proved, false)
            }
            Came::Order(Asks::UndoReadFirst(u), proved) if u.project == self.project.name => {
                self.undo(u, proved, true)
            }
            Came::Order(Asks::Withdraw { project, name, by }, proved) if project == self.project.name => {
                self.may(To::Land, &by)?;
                Ok(Said { done: true, lines: vec![desk::withdraw(self.log, &name, &(by + mark(proved)), since)?] })
            }
            Came::Order(Asks::GiveUp { project, lane, by, why, is_lead }, proved) if project == self.project.name => {
                let lead_proved = is_lead && proved;
                if !lead_proved {
                    self.may(To::Land, &by)?;
                }
                Ok(Said { done: true, lines: vec![self.desk.giveup(self.project, &lane, &(by + mark(proved)), lead_proved, &why, &Wall)?] })
            }
            // Whoever may take a change out by its name may say whether the engine found the right one.
            Came::Order(Asks::Judge { project, name, by, right, why }, proved) if project == self.project.name => {
                self.may(To::Land, &by)?;
                let line = names::judge(self.log, &name, &(by + mark(proved)), right, &why, since)?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Next { project, offers, mut by, family, hold_ms, more }, proved) if project == self.project.name => {
                let family = self.reader(&by, family, proved)?;
                by.push_str(mark(proved));
                let got = if more {
                    self.hands().take_more(self.log, &offers, &by, &family, since.saturating_add(hold_ms), since)?
                } else {
                    self.hands().take(self.log, &offers, &by, &family, since.saturating_add(hold_ms), since)?
                };
                Ok(Said { done: got.is_some(), lines: vec![got.map_or("nothing is left to read for you now".into(), |c| c.as_str().to_owned())] })
            }
            Came::Order(Asks::ReadAfter { project, change, commits, mut by, family, fix, why }, proved) if project == self.project.name => {
                let family = self.reader(&by, family, proved)?;
                by.push_str(mark(proved));
                let line = format!(
                    "{by} ({family}) has read {}: {}",
                    change,
                    match fix.as_ref() {
                        Some(f) => format!("fixed by {f}: {why}"),
                        // A why with no cure committed yet is a finding, not a clean read.
                        None if !why.trim().is_empty() => format!("found, cure under way: {why}"),
                        None => "clean".into(),
                    }
                );
                self.log.append(since, Event::ReadAfter { change, commits, by, family, fix, why })?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Try { project, tip, from, by }, true) if project == self.project.name => {
                self.may(To::Land, &by)?;
                Ok(Said { done: true, lines: vec![(self.tries)(&tip, &from)?] })
            }
            Came::Order(Asks::Round { project, by }, proved) if project == self.project.name => {
                if proved {
                    self.may(To::Land, &by)?;
                }
                self.round_now()
            }
            _ => Err(Fault(format!("this process stands for {}", self.project.name))),
        }));
        let answered = done.is_ok();
        // What the stop cut short is no answer: the order stays taken, and the next process gives its author one.
        if !answered && self.orders.join(STOP).exists() {
            return false;
        }
        // It waits, and goes in again when the push check reads again ([Self::those_that_wait]). Its author hears that once.
        if let (Err(Fault(why)), Some(asked)) = (&done, &change) {
            if why.starts_with(words::BLIND) {
                self.answer(path, Said { done: false, lines: vec![words::say_waits(asked, why)] }, to.filter(|_| !again));
                return true;
            }
        }
        if let (Err(Fault(why)), true) = (&done, retry) {
            (self.say)(&format!("!!!! a change is not done yet, and is asked again: {why}"));
            return false;
        }
        let said = done.unwrap_or_else(|Fault(why)| {
            (self.say)(&format!("!!!! a change is not done: {why}"));
            Said { done: false, lines: vec![format!("not done: {why}")] }
        });
        // A change that went in again by itself is asked once more after a fault, so that is no word for its author.
        self.answer(path, said, to.filter(|_| answered || !again));
        // Nobody has to ask again for a change that lacked only a reader, whether its reader or its refusal came last.
        match tip.map_or(Ok(None), |tip| self.read_since(&tip)) {
            Ok(None) => {}
            Ok(Some(change)) => {
                let (path, ask) = self.again(change);
                self.finish(&path, ask);
            }
            Err(Fault(why)) => (self.say)(&why),
        }
        answered
    }

    pub(super) fn answer(&self, path: &Path, said: Said, to: Option<Whose>) {
        said.lines.iter().for_each(|l| (self.say)(l));
        // A change that went in again by itself has no order.
        if to.is_none() && !path.with_extension("taken").exists() {
            return;
        }
        let there = path.with_extension("said");
        let wrote = serde_json::to_vec(&Heard { said, to }).map_err(std::io::Error::other).and_then(|t| shared::publish_state(&there, &t));
        if let Err(e) = wrote {
            (self.say)(&format!("{}: {e}", there.display()));
        }
        let _ = std::fs::remove_file(path.with_extension("taken")); // fail-open-allow: a taken order that stays is served by nobody
    }

    /// The newest jobs up to that row which answered this test: what each run was, grouped by verdict, naming only its job and box.
    pub(super) fn jobs(&self, test: &TestId, upto: u64, failed: &str, passed: &str) -> Result<String, Fault> {
        Ok(format_jobs(&self.log.after(0, usize::MAX)?, test, upto, failed, passed))
    }

    /// A line for one seat, by the name its file has once. A name in it wakes nobody but the seat it is for.
    pub(super) fn tell_seat(&self, seat: String, name: String, line: &str) {
        let lines = vec![line.replace('@', "(at)")];
        self.answer(&self.orders.join(&name), Said { done: false, lines }, Some(Whose { seat, about: name }));
    }

    /// A line for whoever leads the land of this project, by the name its file has once.
    pub(super) fn tell_lead(&self, name: String, line: &str) {
        let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
        self.tell_seat(seat, name, line);
    }

    /// A line for a change's author when that author is an active seat of the fleet, else whoever leads the land.
    pub(super) fn tell_author_or_lead(&self, author: &str, name: String, line: &str) {
        match active(self.home, author) {
            Some(seat) => self.tell_seat(seat.to_owned(), name, line),
            None => self.tell_lead(name, line),
        }
    }

    fn end_cured(&self, found: unread_book::Found, cure: Oid, line: String) -> Result<(), Fault> {
        let unread_book::Found { change, by: finder, .. } = found;
        let (id, short) = (change.id.as_str()[..12].to_owned(), cure.as_str()[..12].to_owned());
        self.log.append(Wall.now_ms(), Event::ReadAfter {
            change: change.id,
            commits: change.commits,
            by: self.project.name.clone(),
            family: readers::UNKNOWN.to_owned(),
            fix: Some(cure),
            why: line.clone(),
        })?;
        let says = format!("your finding on {id} is ended: {short} on {} says \"{line}\". If it is not cured: fleet land unread found {short} WHY", self.project.trunk);
        self.tell_author_or_lead(seat_of(&finder), format!("found-cured-{id}-{short}"), &says);
        Ok(())
    }

    /// The green line for a red the lead was told stands though it was never green on main ([Self::tell_outs_at]'s
    /// no-change arm): one line names the change that turned it green, once — its file's name keeps a start
    /// again from saying it twice, and a red never told gets no green line either.
    fn tell_cured(&self, e: &Entry, test: &TestId, first_red: &Oid, why: Option<&str>) -> Result<(), Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        // The hunt that ended this very red with no change to take out, while the test had never been green.
        let before = rows.partition_point(|r| r.seq < e.seq);
        let Some(seq) = rows[..before].iter().rev().find_map(|old| match &old.event {
            Event::Hunted { test: t, first_red: f, end: Ending::NoChange, guilty: None, .. } if t == test && f == first_red => Some(old.seq),
            _ => None,
        }) else { return Ok(()) };
        let upto = rows.partition_point(|r| r.seq <= seq);
        if !open_red(&rows[..upto], test, first_red).is_some_and(|r| r.last_green.is_none()) {
            return Ok(());
        }
        // It was told only where its line's file stands: under its own name, or the one a way back wrote.
        let hash = &crypto::sha256_hex(test.to_string().as_bytes())[..12];
        let told = [format!("red-before-fleet-{first_red}-{hash}"), format!("no-change-{first_red}-{hash}")]
            .iter().any(|n| self.orders.join(n).with_extension("said").exists());
        let name = format!("green-{first_red}-{hash}");
        if !told || self.orders.join(&name).with_extension("said").exists() {
            return Ok(());
        }
        // The change that turned it green: the head its hunt passed on, else the newest landing before this row.
        let at = why.and_then(|w| w.strip_prefix(GREEN_ON)).and_then(|w| w.split(|c: char| !c.is_ascii_hexdigit()).next())
            .and_then(|c| Oid::try_from(c.to_owned()).ok());
        let change = at.and_then(|c| rows[..before].iter().rev().find_map(|r| match &r.event { Event::Landed(l) if l.place.commit == c => Some(l.change.0.clone()), _ => None }))
            .or_else(|| rows[..before].iter().rev().find_map(|r| match &r.event { Event::Landed(l) if l.undoes.is_none() => Some(l.change.0.clone()), _ => None }));
        let Some(change) = change else { return Ok(()) };
        // The same claim as the no-change line's: "before" only where the hunt's ask on the commit before
        // the first change Fleet landed failed there.
        let said = began(before_first(&rows, test));
        let line = format!("{test} on {} is green again: {change} turned it green. It {}, and nothing was taken out of main for it", self.project.trunk, said.strip_prefix("it ").unwrap_or(said));
        self.tell_lead(name, &line);
        Ok(())
    }

    /// Takes up what the process before this one held on its way back, by the rows up to `upto`, which [Self::tell_outs] reads
    /// no more: its author hears of it, or it is on main. The room takes a word once.
    pub(super) fn wait_again(&self, upto: u64, now_ms: u64) -> Result<(), Fault> {
        const DAY_MS: u64 = 86_400_000;
        let rows = self.log.after(0, usize::MAX)?;
        let seen = &rows[..rows.partition_point(|r| r.seq <= upto)];
        let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
        for e in seen.iter().filter(|e| now_ms.saturating_sub(e.at_ms) < DAY_MS) {
            let Event::TakenOut { change, commit, because, .. } = &e.event else { continue };
            if let Some(guilty) = engine::stood_on(because) {
                // What is already back is not waited for, as the row this process reads for itself does not wait for it.
                if !out_settled(seen, e.seq, change, commit) {
                    waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane: None, seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                }
            } else if let Some(guilty) = engine::went_with_its_lane(because) {
                if !out_settled(seen, e.seq, change, commit) && !lane_stayed_out(seen, e.seq, change, commit, guilty) {
                    let alone = seen.iter().any(|r| r.seq > e.seq && matches!(&r.event, Event::Beat { did, .. } if words::lane_alone(did) == Some(guilty)));
                    waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane: (!alone).then(|| because.clone()), seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                }
            }
        }
        Ok(())
    }

    pub(super) fn tell_taken_out(&self, change: &ChangeId, commit: &Oid, because: &Because, seq: u64, at_ms: u64) -> Result<(), Fault> {
        let named = |commit: &Oid, whose: &str, at_ms: u64| format!("{commit}-{at_ms}-{}", &crypto::sha256_hex(whose.as_bytes())[..12]);
        let rows = self.log.after(0, usize::MAX)?;
        let (why, by) = match because {
            Because::Test(test) if take_out::by_main_heads(&rows, commit) => {
                (format!("the test {test}: {}", take_out::BY_HEADS), "")
            }
            Because::Test(test) => {
                let runs = self.jobs(test, seq, "red with it", "green without it")?;
                let why = if runs.is_empty() { format!("the test {test} is red with it") } else { format!("the test {test} is {runs}") };
                (why, "")
            }
            Because::Word { by, why } => (format!("{by}: {why}"), seat_of(by)),
        };
        let or = if is_own_out(because) { " If it was the wrong one, enter it again as it is: that brings it back once" } else { "" };
        let landed = rows.iter().rev().filter(|r| r.seq < seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.place.commit.clone()) } else { None });
        let live = landed.map_or_else(String::new, |landed| live_says(&self.out.live_at, self.store, &landed, commit));
        let author = rows.iter().rev().filter(|r| r.seq <= seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned()) } else { None });
        let Some(seat) = author.filter(|a| !a.is_empty() && a != by) else { return Ok(()) };
        let rf_note = if desk::undo_held_read_first(&rows, commit) { " Another family must read the new tip first (fleet land read SHA)." } else { "" };
        let name = named(commit, &change.0, at_ms);
        let line = format!("{} went out of {} by {commit}: {why}.{live} {}{or}{rf_note}", change.0, self.project.trunk, words::say_cure_next(desk::branch_of(change)));
        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
        Ok(())
    }

    /// Tells the lead of an author whose reader hears nothing: his [UNREAD_IN_A_ROW]th change in a row went to main unanswered at the end of its wait ([Project::reader_wait_ms]), and the oldest of them landed [READ_TAKES_MS] or more before this one, so no reader can be through with the first yet inside a shorter burst.
    pub(super) fn tell_unread_in_a_row(&self, new: &[Entry]) {
        let wait = |author: &str| self.project.reader_wait_ms.get(seat_of(author).trim());
        let (Some(first), Some(last)) = (new.iter().find(|e| matches!(&e.event, Event::Landed(l) if wait(&l.author).is_some())), new.last()) else { return };
        let rows = self.log.only(|e| match e {
            Event::Asked(Change { author, .. }) | Event::Landed(Landed { author, .. }) | Event::Refused { author, .. } => wait(author).is_some(),
            Event::Beat { did, .. } => words::no(did).is_some(),
            _ => matches!(e, Event::Read { .. } | Event::ReadAfter { .. }),
        });
        // `fleet land unread` names a landed change by its commit on main, not by its lane's tip.
        let mut by_commit = HashMap::<Oid, &Change>::new();
        let (mut open, mut answers, mut spells, mut by_tip) = (HashMap::new(), HashMap::<Oid, Vec<_>>::new(), HashMap::<String, (Option<(String, u64)>, Vec<(u64, Oid, String)>)>::new(), HashMap::<Oid, &Change>::new());
        for e in rows.iter().take_while(|e| e.seq <= last.seq) {
            let asked: Option<&Change> = e.event.answers().and_then(|id| open.remove(id));
            match &e.event {
                Event::Asked(c) if c.through.is_none() => {
                    by_tip.insert(c.tip.clone(), c);
                    open.insert(&c.id, c);
                }
                Event::Read { tip, by, family, .. } => {
                    answers.entry(tip.clone()).or_default().push((by.clone(), family.clone(), e.at_ms));
                    if let Some(c) = by_tip.get(tip).copied().filter(|c| readers::answers(by, family, c)) {
                        let author = seat_of(&c.author).trim();
                        if let Some((read, row)) = spells.get_mut(author).filter(|(_, row)| !row.is_empty()) {
                            *read = Some((seat_of(by).to_owned(), e.at_ms));
                            row.clear();
                        }
                    }
                }
                Event::ReadAfter { change, commits, by, family, .. } => {
                    let read_of = std::iter::once(change).chain(commits).find_map(|oid| by_tip.get(oid).or_else(|| by_commit.get(oid)).copied());
                    if let Some(c) = read_of.filter(|c| readers::answers(by, family, c)) {
                        if let Some((read, row)) = spells.get_mut(seat_of(&c.author).trim()).filter(|(_, row)| !row.is_empty()) {
                            *read = Some((seat_of(by).to_owned(), e.at_ms));
                            row.clear();
                        }
                    }
                }
                Event::Beat { did, .. } => {
                    if let Some(no) = words::no(did) {
                        answers.entry(no.tip.clone()).or_default().push((no.by.clone(), no.family.clone(), e.at_ms));
                        if let Some(c) = by_tip.get(&no.tip).copied().filter(|c| readers::answers(&no.by, &no.family, c)) {
                            let author = seat_of(&c.author).trim();
                            if let Some((read, row)) = spells.get_mut(author).filter(|(_, row)| !row.is_empty()) {
                                *read = Some((seat_of(&no.by).to_owned(), e.at_ms));
                                row.clear();
                            }
                        }
                    }
                }
                _ => {}
            }
            let Some((c, ms)) = asked.and_then(|c| Some((c, wait(&c.author)?))) else { continue };
            if let Event::Landed(l) = &e.event {
                by_commit.insert(l.place.commit.clone(), c);
            }
            let author = seat_of(&c.author).trim();
            let (read, row) = spells.entry(author.to_owned()).or_insert((None, Vec::new()));
            if let Some((by, _, at_ms)) = answers.get(&c.tip).and_then(|all| all.iter().rev().find(|(by, family, _)| readers::answers(by, family, c))) {
                *read = Some((seat_of(by).to_owned(), *at_ms));
                row.clear();
            } else if let (Event::Landed(l), true) = (&e.event, e.at_ms >= c.asked_at_ms.saturating_add(*ms)) {
                row.push((e.at_ms, l.place.commit.clone(), format!("{} ({})", l.change.0, &l.place.commit.as_str()[..12])));
                if row.len() < UNREAD_IN_A_ROW || e.seq < first.seq || e.at_ms < row[0].0.saturating_add(READ_TAKES_MS) {
                    continue;
                }
                let read = read.as_ref().map_or_else(|| "nobody in this log ever read him before".to_owned(), |(by, at_ms)| format!("the last who read him was {by}, {}", pacific(*at_ms)));
                let names: Vec<&str> = row.iter().map(|(_, _, name)| name.as_str()).collect();
                let line = format!("{} changes of {author} in a row went to {} with nobody's answer at the end of their wait, since {}: {}; {read}. Next: ask that reader whether its bell runs, and have these read: fleet land read SHA",
                    row.len(), self.project.trunk, pacific(row[0].0), names.join(", "));
                self.tell_lead(format!("unread-in-a-row-{author}-{}", row[0].1), &line);
            }
        }
    }

    /// Tells the author of a change that went out, or that a red test proves guilty: nobody waits for such a word.
    /// The number of the last row it looked at.
    /// And tells whoever leads the land of what came past the door and is red by the look for secrets.
    pub(super) fn tell_outs(&self, from: u64) -> Result<u64, Fault> {
        self.tell_outs_at(from, Wall.now_ms())
    }

    pub(super) fn tell_outs_at(&self, from: u64, now_ms: u64) -> Result<u64, Fault> {
        // By what a fold of the log leaves as it is. A row's number is not that: a process that begins right after a fold told twice.
        let named = |commit: &Oid, whose: &str, at_ms: u64| format!("{commit}-{at_ms}-{}", &crypto::sha256_hex(whose.as_bytes())[..12]);
        let new = self.log.after(from, usize::MAX)?;
        self.tell_unread_in_a_row(&new);
        let has_flagged = new.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty()));
        let global = self.home.join("_global");
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&global, seat);
        let (asked_tip, mut flagged_turn, pairs, seats, trait_rows, deadline_s) = if has_flagged {
            let all = self.log.after(0, usize::MAX)?;
            // Match Desk::reads: a lane name can be handed in again before this notice goes out.
            let mut tips = HashMap::new();
            let mut prior = 0usize;
            for row in &all {
                match &row.event {
                    Event::Asked(c) if c.through.is_none() => {
                        tips.insert((c.id.clone(), c.asked_at_ms), c.tip.clone());
                    }
                    Event::Landed(l) if row.seq <= from && l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() => {
                        prior += 1;
                    }
                    _ => {}
                }
            }
            let fab = Product::fab(&fabhome::beside(self.home), Some(&global), Catalog::shipped_fab());
            let pairs = next::words_of(&fab, "land.read.pairs").unwrap_or_default();
            let deadline_s = DEFAULT_READ_DEADLINE_S;
            let seats = with_facts(self.home, |facts| super::alone::may_read(self.project, facts)).unwrap_or_default();
            (tips, prior, pairs, seats, role_trait_rows(self.home), deadline_s)
        } else {
            (HashMap::new(), 0, Vec::new(), Vec::new(), Vec::new(), DEFAULT_READ_DEADLINE_S)
        };
        let claims = self.log.only(|e| matches!(e, Event::Reading { .. } | Event::ReadingOver { .. } | Event::Read { .. }
            | Event::ReadAfter { .. } | Event::Reread { .. } | Event::Asked(_) | Event::Landed(_))
            || matches!(e, Event::Beat { did, .. } if words::no(did).is_some())
            || e.answers().is_some());
        let pick = Picker::new(self.home, &trait_rows, seat_role).with_silent(&claims);
        for e in &new {
            if let Event::Landed(l) = &e.event {
                if l.undoes.is_none() {
                    self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner).retain(|w| w.change != l.change);
                }
                if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() {
                    let author = seat_of(&l.author);
                    let author_fam = with_facts(self.home, |facts| right::family_of(author, facts))
                        .unwrap_or_else(|| self.project.family_of(author, fleetd_land::readers::UNKNOWN));
                    let dangers = l.touched.human_labels();
                    let urgent = if l.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "URGENT (deletes/migration — read before live) " } else { "" };
                    let first_rank = l.touched.dangers.iter().any(|d| d.veto_rank() <= 1);
                    let picked = pick_flagged_reader(author, &author_fam, &seats, &pairs, flagged_turn, first_rank, &pick);
                    flagged_turn += 1;
                    let lead = self.lead();
                    let nobody = picked.is_none().then(|| format!(" — {}", nobody_words(&left_out(author, &author_fam, &seats, &[], &pick), lead.as_deref())));
                    let seat = picked.as_ref().map(|(s, _)| s.clone()).or(lead).unwrap_or_else(|| self.project.name.clone());
                    let tip = asked_tip.get(&(l.change.clone(), l.asked_at_ms));
                    let read_target = tip.or_else(|| (self.project.commits == fleetd_land::kinds::Commits::Squash).then_some(&l.place.commit));
                    let stem = format!("flagged-read-{}-{}", &l.place.commit.as_str()[..12], e.at_ms);
                    let reader_fam = seats.iter().find(|(s, _)| picked.as_ref().is_some_and(|(p, _)| p == s))
                        .map(|(_, f)| f.clone()).unwrap_or_else(|| fleetd_land::readers::UNKNOWN.to_owned());
                    let minutes = ((deadline_s / 60.0).ceil() as u64).max(1);
                    let line = format!(
                        "[ACT] {urgent}first-rank read ({}, {minutes} min to read), {}: {} (lane tip {}, landed {}) by {author} landed flagged unread ({}) — {} — readers elsewhere: {}",
                        picked.as_ref().map(|(_, r)| r.word().to_owned()).unwrap_or_else(|| "pair".to_owned()),
                        self.project.name,
                        l.change.0,
                        tip.map_or("unknown", Oid::as_str),
                        l.place.commit,
                        dangers.join(", "),
                        read_target.map_or_else(|| "lane tip missing: ask the author in the room, do not read the merge".to_owned(),
                            |t| look_of(self.home, &self.project.name, &l.place.parent, &l.place.commit, t) + &flagged_tail()),
                        readers_elsewhere(self.home, &self.project.name, l)
                    );
                    let store_path = desk::store_of(self.home, &self.project.name);
                    let put_back = read_target.map(|t| self.desk.put_back(&self.project.name, t)).unwrap_or_default();
                    let tests = read_target.map(|t| format!(" — {}", tests_on_commit(self.fab, &store_path, &[t.as_str(), l.place.commit.as_str()], branch_of(&l.change)))).unwrap_or_default();
                    let line = line + nobody.as_deref().unwrap_or_default() + &put_back + &tests + words::READ_HOW;
                    // ONE claim: the ask is written to the log too, so `lanefill.unread_readers` does not start a second
                    // reader beside it. Its count reads `Event::Reading` as a claim on the change (unread.rs:322) and
                    // looks it up by the group's LAST commit, not by the merge commit on main (unread.rs:526), so the
                    // claim is keyed on the tip the reader is told to read. `append_unless` keeps it to one however many
                    // rounds ask over it.
                    if let Some(read_target) = read_target.filter(|_| picked.is_some()) {
                        let _ = self.log.append_unless(
                            |e| matches!(e, Event::Reading { change, .. } if *change == *read_target),
                            from, e.at_ms,
                            Event::Reading { change: read_target.clone(), by: seat.clone(), family: reader_fam,
                                            until_ms: now_ms + (deadline_s * 1000.0) as u64 });
                    }
                    // Not done: the reader has something to do. Only such a said gets `@SEAT` from [untaken], and a row
                    // without it rings nobody while the claim above holds the automatic reader off.
                    self.answer(&self.orders.join(&stem), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: stem }));
                }
                continue;
            }
            if let Some(scan) = if let Event::Beat { did, .. } = &e.event { words::past_scan(did) } else { None } {
                let name = named(&scan.commit, words::PAST_SCAN, e.at_ms);
                let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
                // A name in it wakes nobody but the seat it is for.
                let lines = vec![scan.line().replace('@', "(at)")];
                self.answer(&self.orders.join(&name), Said { done: false, lines }, Some(Whose { seat, about: name }));
                continue;
            }
            if let Some(guilty) = if let Event::Beat { did, .. } = &e.event { words::lane_alone(did) } else { None } {
                self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner).iter_mut().filter(|w| w.guilty == guilty).for_each(|w| w.same_lane = None);
                continue;
            }
            if let Some(re) = if let Event::Beat { did, .. } = &e.event { words::reentered(did) } else { None } {
                {
                    let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                    waiting.retain(|w| !(w.change == re.change && w.out == re.out));
                    waiting.iter_mut().filter(|w| w.guilty == re.guilty.0).for_each(|w| w.since_ms = w.since_ms.max(e.at_ms));
                }
                if let Some(line) = words::say_innocent_out(&self.project.trunk, &re) {
                    let rows = self.log.after(0, usize::MAX)?;
                    let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| {
                        if let Event::Landed(l) = &r.event {
                            (l.change == re.change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned())
                        } else {
                            None
                        }
                    });
                    if let Some(seat) = author.filter(|a| !a.is_empty()) {
                        let name = named(&re.out, &re.change.0, e.at_ms);
                        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                    }
                }
                continue;
            }
            if let Some(none) = if let Event::Beat { did, .. } = &e.event { words::no_answer(did) } else { None } {
                let first = crypto::sha256_hex(none.tests.first().map(ToString::to_string).unwrap_or_default().as_bytes());
                let name = format!("no-answer-{}-{}", e.at_ms, &first[..12]);
                let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
                let job = if none.job.is_empty() { String::new() } else { format!("; fab job log {}", none.job) };
                let line = format!("no verdict is a red: two rounds in a row got no answer of {} on {}; its job says \"{}\"{job}. Nothing goes out for it", words::first_tests(&none.tests, none.of), self.project.trunk, none.words);
                self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                continue;
            }
            // A row's limits name a change to its author when the author is an active seat of the fleet, else to whoever leads the land.
            match &e.event {
                Event::Stays { change, why, .. } if why.contains(BY_ROW) => {
                    let author = self.log.after(0, usize::MAX)?.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.author.clone()) } else { None }).unwrap_or_default();
                    let line = format!("{} stays on {}: {why}", change.0, self.project.trunk);
                    self.tell_author_or_lead(&author, format!("stays-{}", &crypto::sha256_hex(line.as_bytes())[..12]), &line);
                    continue;
                }
                Event::Hunted { test, first_red, guilty: Some(change), why: Some(why), .. } if why.contains(BY_ROW) => {
                    let rows = self.log.after(0, usize::MAX)?;
                    if rows.iter().any(|old| old.seq < e.seq && old.event == e.event) {
                        continue;
                    }
                    let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.author.clone()) } else { None }).unwrap_or_default();
                    let runs = self.jobs(test, e.seq, "red with it", "green without it")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let line = format!("{} by {author} makes the test {test} red and is still on {}: {why}{runs}", change.0, self.project.trunk);
                    self.tell_author_or_lead(&author, format!("stays-{first_red}-{}", &crypto::sha256_hex(format!("{test}{}", change.0).as_bytes())[..12]), &line);
                    continue;
                }
                // With limits on, whoever leads the land hears the shaky by name: a red that passed when it was asked again.
                Event::Hunted { test, first_red, end, guilty: None, why } if (self.out.only_asked || !self.out.leave.is_empty()) && (*end == Ending::Unsteady || why.as_deref().is_some_and(|w| w.starts_with(&format!("{GREEN_ON}{first_red}")))) => {
                    let runs = self.jobs(test, e.seq, "red", "green when asked again")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let line = format!("shaky: {test} was red on {} and passed when it was asked again. Nothing was taken out{runs}", self.project.trunk);
                    self.tell_lead(format!("shaky-{first_red}-{}", &crypto::sha256_hex(test.to_string().as_bytes())[..12]), &line);
                    continue;
                }
                // A hunt that ends with no change to take out leaves the red standing on main: whoever leads the land
                // hears it once, with the job that showed it — its first-red line said only the start of it. The red
                // may be over already — a start again looks before it says main stays red — and a red that was never
                // green began where the log begins: "before the first change Fleet landed" only where the hunt's ask
                // on the commit before that change failed there; nothing is taken out for it either way.
                Event::Hunted { test, first_red, end: Ending::NoChange, guilty: None, .. } => {
                    let rows = self.log.after(0, usize::MAX)?;
                    let Some(red) = open_red(&rows, test, first_red).filter(|r| matches!(r.ended, Some((Ending::NoChange, _)))) else { continue };
                    let runs = self.jobs(test, e.seq, "red", "green")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let hash = &crypto::sha256_hex(test.to_string().as_bytes())[..12];
                    let (name, line) = if red.last_green.is_none() {
                        let before = before_first(&rows, test);
                        let name = if before == Some(true) { format!("red-before-fleet-{first_red}-{hash}") } else { format!("no-change-{first_red}-{hash}") };
                        (name, format!("the hunt of {test} on {} ended: {}, and no change turns it green{runs}. Nothing is taken out of main for it; fleet land heads shows it", self.project.trunk, began(before)))
                    } else {
                        (format!("no-change-{first_red}-{hash}"),
                            format!("the hunt of {test} on {} ended: no change turns it green{runs}. Main stays red; fleet land heads shows it", self.project.trunk))
                    };
                    self.tell_lead(name, &line);
                    continue;
                }
                // A red told as the project's own is over: one line names the change that turned it green.
                Event::Hunted { test, first_red, end: Ending::Cured, guilty: None, why } => {
                    self.tell_cured(e, test, first_red, why.as_deref())?;
                    continue;
                }
                _ => {}
            }
            let (change, name, line, by, done) = match &e.event {
                Event::TakenOut { change, commit, because, .. } => {
                    let wait = engine::stood_on(because).map(|g| (g, None)).or_else(|| engine::went_with_its_lane(because).map(|g| (g, Some(because.clone()))));
                    if let Some((guilty, same_lane)) = wait {
                        let after = self.log.after(e.seq, usize::MAX)?;
                        let settled = out_settled(&after, e.seq, change, commit);
                        if !settled {
                            let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                            if !waiting.iter().any(|w| w.change == *change && w.out == *commit) {
                                waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane, seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                            }
                        }
                        continue;
                    }
                    let stayed: Vec<WaitingBack> = {
                        let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                        let mut out = Vec::new();
                        waiting.retain(|w| {
                            if w.same_lane.is_some() && w.guilty == change.0 {
                                out.push(WaitingBack { change: w.change.clone(), out: w.out.clone(), guilty: w.guilty.clone(), same_lane: w.same_lane.clone(), seq: w.seq, at_ms: w.at_ms, since_ms: w.since_ms });
                                false
                            } else {
                                true
                            }
                        });
                        out
                    };
                    for w in stayed {
                        if let Some(because) = w.same_lane {
                            self.tell_taken_out(&w.change, &w.out, &because, w.seq, w.at_ms)?;
                        }
                    }
                    self.tell_taken_out(change, commit, because, e.seq, e.at_ms)?;
                    continue;
                }
                // A hunt that comes to the same again has nothing new to tell.
                Event::Hunted { guilty: Some(_), .. } if self.log.after(0, usize::MAX)?.iter().any(|old| old.seq < e.seq && old.event == e.event) => continue,
                // The tests one change brought red are one thing to cure: the first of them is told.
                Event::Hunted { guilty: Some(change), why: Some(why), .. } if why.starts_with(BORN_RED) && told_born(&self.log.after(0, usize::MAX)?, e.seq, change) => continue,
                Event::Hunted { test, first_red, end, guilty: Some(change), why } => {
                    let proving = engine_still_proving(*end, why.as_deref());
                    // An undo cannot take out what does not come out alone, so it is not offered.
                    let next = if let Some(why) = why.as_deref().filter(|why| why.starts_with(NOT_ALONE)) {
                        let repairs = take_out::say_repairs("its author");
                        match why.split_once(SAYS) {
                            Some((files, line)) => format!(": {files} {repairs}.{SAYS}{line}"),
                            None => format!(": {why}. {repairs}"),
                        }
                    } else { match (proving, why.as_deref().filter(|why| has_said_all(*end, Some(why))), why.as_deref().and_then(|why| why.split_once(SAYS))) {
                        (true, _, Some((_, line))) => format!(".{SAYS}{line}. The engine is still proving it and takes it out by itself if it is proven"),
                        (true, _, None) => ". The engine is still proving it and takes it out by itself if it is proven".into(),
                        (false, Some(why), _) => format!(": {why}"),
                        (false, None, Some((_, line))) => format!(".{SAYS}{line}. Next: enter its cure, or fleet land undo {} WHY", change.0),
                        (false, None, None) => format!(". Next: enter its cure, or fleet land undo {} WHY", change.0),
                    } };
                    (change, named(first_red, &test.to_string(), e.at_ms), format!("{} makes the test {test} red and is still on {}{next}", change.0, self.project.trunk), "", proving)
                }
                _ => continue,
            };
            let rows = self.log.after(0, usize::MAX)?;
            let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned()) } else { None });
            let Some(seat) = author.filter(|a| !a.is_empty() && a != by) else { continue };
            self.answer(&self.orders.join(&name), Said { done, lines: vec![line] }, Some(Whose { seat, about: name }));
        }
        let expired: Vec<WaitingBack> = {
            let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
            let mut due = Vec::new();
            waiting.retain(|w| {
                if now_ms.saturating_sub(w.since_ms) >= WAIT_BACK_MS {
                    due.push(WaitingBack { change: w.change.clone(), out: w.out.clone(), guilty: w.guilty.clone(), same_lane: w.same_lane.clone(), seq: w.seq, at_ms: w.at_ms, since_ms: w.since_ms });
                    false
                } else {
                    true
                }
            });
            due
        };
        if !expired.is_empty() {
            let rows = self.log.after(0, usize::MAX)?;
            for w in expired {
                let settled = (w.same_lane.is_some() && lane_stayed_out(&rows, w.seq, &w.change, &w.out, &w.guilty))
                    || out_settled(&rows, w.seq, &w.change, &w.out);
                if settled {
                    continue;
                }
                let author = rows.iter().rev().filter(|r| r.seq <= w.seq).find_map(|r| {
                    if let Event::Landed(l) = &r.event {
                        (l.change == w.change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned())
                    } else {
                        None
                    }
                });
                if let Some(seat) = author.filter(|a| !a.is_empty()) {
                    let name = named(&w.out, &w.change.0, w.at_ms);
                    // Told once for the take-out, however many processes begin after it: this notice falls back on what
                    // the engine did not finish, and a start again has nothing new of it to say.
                    let told_once = {
                        let mut reds = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
                        let fresh = reds.told.insert(name.clone());
                        reds.dirty |= fresh;
                        fresh
                    };
                    if told_once {
                        let line = words::say_innocent_unfinished(&self.project.trunk, &w.change, &w.out, &w.guilty);
                        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                        // The ledger holds the marks of a start again: write it now, so a stop before the reds' own next
                        // round does not lose it and tell once more.
                        let mut reds = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Err(Fault(why)) = reds.flush() {
                            (self.say)(&why);
                        }
                    }
                }
            }
        }
        Ok(new.last().map_or(from, |e| e.seq))
    }

    /// At the second failure of a red on one head, without a pass between, its own line is told once: to the authors of
    /// up to six suspects its words name, or of those who touched its crate when the words name none, and to the room's
    /// one line when nobody is left. It accuses nobody and takes nothing out; the hunt goes on as it did. A further red of
    /// the same head that shares a named suspect with a told one is one cause: it waits for the round's end, and all that
    /// wait there are one line.
    pub(super) fn tell_red_lines(&self) -> Result<(), Fault> {
        /// So many looks a red whose job words could not be read has before it is settled without them.
        const TRIES: u8 = 5;
        let mut state = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = self.log.after(state.read_to, usize::MAX)?;
        if rows.is_empty() {
            return state.flush();
        }
        state.read_to = rows.last().map_or(state.read_to, |e| e.seq);
        let mut round_ended = false;
        for e in &rows {
            match &e.event {
                // A round that asked is over, or nothing is open any more: what waits is told.
                Event::Beat { part, did, ended, tally, .. } if part == behind::PART => {
                    round_ended |= ended.is_some() || tally.clone().or_else(|| behind::tally(did)).is_some_and(|t| t.due == 0);
                }
                Event::Answered(p) if p.answer == Answer::Failed => {
                    if let Check::Test(test) = &p.check {
                        state.proofs.entry((test.clone(), p.place.commit.clone())).or_insert_with(|| p.clone());
                    }
                }
                Event::Landed(l) => {
                    state.landed_at.entry(l.place.commit.clone()).or_insert(e.seq);
                    state.moved.push((e.seq, e.at_ms, l.clone()));
                    if l.undoes.is_none() {
                        state.landeds.insert(l.change.clone(), l.clone());
                    }
                }
                _ => {}
            }
        }
        state.reader.read(&rows);
        // Reds whose line is settled and that main has not moved on: told one by one, or together when MANY REDS names
        // their head.
        let mut pending: Vec<(heads::OpenRed, heads::RedWords)> = Vec::new();
        // Read once each, however many reds are of one job.
        let mut printed: HashMap<String, Option<String>> = HashMap::new();
        let mut greens: Option<HashMap<TestId, Arc<fleetd_land::Green>>> = None;
        let open = state.reader.open();
        let tests: BTreeSet<TestId> = open.iter().map(|r| r.test.clone()).collect();
        for red in open {
            let of = (red.test.clone(), red.first_red.clone());
            // The first failure on a head may be a flake; the second, without a pass between, is the red confirmed.
            // Not settled: red again after the take-out, it is told.
            if state.done.contains(&of) || red.fails < 2 || taken_out(&state, &red) {
                continue;
            }
            if let Some(said) = state.held.get(&of) {
                pending.push((red, said.clone()));
                continue;
            }
            let Some(proof) = state.proofs.get(&of) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            // The reds lock is held while the job's words are fetched: harmless with this its only taker; were that to
            // change, the words would be read before the lock is taken.
            let Some(words) = printed.entry(proof.job.clone()).or_insert_with(|| (self.words)(proof)) else {
                let tries = state.tries.entry(of.clone()).or_default();
                *tries += 1;
                if *tries >= TRIES {
                    state.done.insert(of);
                    state.dirty = true;
                }
                continue;
            };
            // fail-open-allow: without a green run the red keeps all its words
            let greens = greens.get_or_insert_with(|| heads::greens(&self.log.after(0, usize::MAX).unwrap_or_default(), &tests, &|p| (self.words)(p)));
            let green = greens.get(&red.test).cloned().unwrap_or_default();
            let Some(said) = heads::red_says(words, &green, &red.test) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            if state.told.contains(&said.line) {
                state.done.insert(of);
                state.dirty = true;
                continue;
            }
            match moved_on(&state, &red, &said.line) {
                Some(moved) => self.tell_one(&mut state, &red, &said, Some(moved)),
                None => pending.push((red, said)),
            }
        }
        // Reds that first ran red on one head and are told together: MANY REDS names the head, so its singles are not told
        // one by one — one line says the commonest words, the suspects and how many.
        let mut groups: BTreeMap<Oid, Vec<(heads::OpenRed, heads::RedWords)>> = BTreeMap::new();
        for (red, said) in pending {
            groups.entry(red.first_red.clone()).or_default().push((red, said));
        }
        for (head, members) in groups {
            let (mut wait, fresh): (Vec<_>, Vec<_>) = members.into_iter().partition(|(red, said)| self.told_of(&state, red, said));
            if fresh.len() >= engine::many::MANY_REDS {
                self.tell_many(&mut state, &head, fresh);
            } else {
                for (red, said) in fresh {
                    if self.told_of(&state, &red, &said) {
                        wait.push((red, said));
                    } else {
                        self.tell_one(&mut state, &red, &said, None);
                    }
                }
            }
            if round_ended && !wait.is_empty() {
                self.tell_more(&mut state, &head, wait);
            } else {
                state.held.extend(wait.into_iter().map(|(red, said)| ((red.test, red.first_red), said)));
            }
        }
        state.flush()
    }

    /// Whom a red's line names: up to six suspects its words name, else those who touched its crate, else the suspects
    /// themselves newest first — the names `fleet land heads` gives it.
    pub(super) fn suspects<'s>(&self, state: &'s RedSaid, red: &heads::OpenRed, said: &heads::RedWords) -> (Vec<&'s Landed>, Picked) {
        let all: Vec<&Landed> = red.suspects.iter().filter_map(|c| state.landeds.get(c)).collect();
        let named = heads::named_by(&said.line, &said.diff, &all, self.trees, RED_NAMED);
        if !named.is_empty() {
            return (named.into_iter().map(|n| all[n]).collect(), Picked::Words);
        }
        let touched: Vec<&Landed> = red.suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| touches_crate(l, &red.test)).take(RED_NAMED).collect();
        if !touched.is_empty() {
            return (touched, Picked::Crate);
        }
        (red.suspects.iter().rev().filter_map(|c| state.landeds.get(c)).take(RED_NAMED).collect(), Picked::Suspects)
    }

    /// Whether a suspect of this red is named already on its head.
    pub(super) fn told_of(&self, state: &RedSaid, red: &heads::OpenRed, said: &heads::RedWords) -> bool {
        state.named.get(&red.first_red).is_some_and(|told| self.suspects(state, red, said).0.iter().any(|l| told.contains(&l.change)))
    }

    /// The reds of one head that waited because their suspects were named there already: one line for all of them.
    pub(super) fn tell_more(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, heads::RedWords)>) {
        /// At most this many tests the line names.
        const TESTS: usize = 10;
        let told = state.named.get(head);
        let mut shared: BTreeMap<&str, &Landed> = BTreeMap::new();
        for (red, said) in &members {
            for l in self.suspects(state, red, said).0.into_iter().filter(|l| told.is_some_and(|t| t.contains(&l.change))) {
                shared.insert(l.change.0.as_str(), l);
            }
        }
        let n = members.len();
        let lanes = shared.keys().copied().collect::<Vec<_>>().join(", ");
        let mut tests = members.iter().take(TESTS).map(|(red, _)| red.test.to_string()).collect::<Vec<_>>().join(", ");
        if n > TESTS {
            tests = format!("{tests} and {} more", n - TESTS);
        }
        let reds = if n == 1 { "red" } else { "reds" };
        let commit = head.as_str().get(..12).unwrap_or_default();
        let text = format!("{n} more {reds} on {commit} with the same suspect(s) {lanes}: {tests}");
        let mut seats: Vec<&str> = shared.values().map(|l| seat_of(&l.author)).filter(|s| !s.is_empty()).collect();
        seats.sort_unstable();
        seats.dedup();
        let seats = seats.join(", ");
        let stem = format!("redline-{}-{}", &crypto::sha256_hex(format!("{head}:{tests}").as_bytes())[..12], &crypto::sha256_hex(seats.as_bytes())[..12]);
        let seat = if seats.is_empty() { self.lead().unwrap_or_else(|| self.project.name.clone()) } else { seats };
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, Some(Whose { seat, about: stem.clone() }));
        for (red, said) in members {
            state.told.insert(said.line);
            state.held.remove(&(red.test.clone(), red.first_red.clone()));
            state.done.insert((red.test, red.first_red));
        }
        state.dirty = true;
    }

    /// One red's own line, told once to the authors of its suspects — or to nobody when a landing after its first-red
    /// head already touched the file it names or the test's own: main has moved on, and its answer comes with the next
    /// round. It accuses nobody and takes nothing out; the hunt goes on as it did.
    pub(super) fn tell_one(&self, state: &mut RedSaid, red: &heads::OpenRed, said: &heads::RedWords, moved: Option<(Landed, String, u64)>) {
        let line = said.line.as_str();
        let (picked, pick) = self.suspects(state, red, said);
        let ids: Vec<ChangeId> = picked.iter().map(|l| l.change.clone()).collect();
        let commit = red.first_red.as_str().get(..12).unwrap_or_default();
        let job = if red.job.is_empty() { String::new() } else { format!("; fab job log {}", red.job) };
        let first = crypto::sha256_hex(line.as_bytes());
        let head = format!("first red of {} on {} at {commit}: its job says \"{line}\"", red.test, self.project.trunk);
        let (mut text, stem, mut to) = self.red_said(&first[..12], head, &picked, pick, &job, false);
        if let Some((l, file, at_ms)) = moved {
            let landed = utc(at_ms);
            let file = file.rsplit('/').next().unwrap_or(file.as_str());
            text = format!("{text}; main has moved on: {}, landed {}, touches {}; its answer comes with the next round", l.change.0, &landed[..5], file);
            to = None;
        }
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, to);
        state.named.entry(red.first_red.clone()).or_default().extend(ids);
        state.told.insert(line.to_owned());
        state.done.insert((red.test.clone(), red.first_red.clone()));
        state.dirty = true;
    }

    /// The reds of one head told as one line: the commonest of their own lines, how many share it, and the suspects it
    /// names — or those who touched a member's crate when it names none. It accuses nobody and takes nothing out.
    pub(super) fn tell_many(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, heads::RedWords)>) {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, said) in &members {
            *counts.entry(said.line.as_str()).or_default() += 1;
        }
        // The commonest line; of equals the first by name, so the same head says the same line every time.
        let Some((line, share)) = counts.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))).map(|(l, c)| (*l, *c)) else { return };
        let key = format!("many:{}:{line}", head.as_str());
        if state.told.contains(&key) {
            for (red, _) in members {
                state.done.insert((red.test, red.first_red));
            }
            state.dirty = true;
            return;
        }
        let mut seen = HashSet::new();
        let suspects: Vec<ChangeId> = members
            .iter()
            .flat_map(|(red, _)| red.suspects.iter())
            .filter(|c| seen.insert((*c).clone()))
            .cloned()
            .collect();
        let held: Vec<&Landed> = suspects.iter().filter_map(|c| state.landeds.get(c)).collect();
        let diff: BTreeSet<String> = members
            .iter()
            .filter(|(_, said)| said.line == line)
            .flat_map(|(_, said)| said.diff.iter().cloned())
            .collect();
        let named = heads::named_by(line, &diff, &held, self.trees, RED_NAMED);
        let (picked, pick): (Vec<&Landed>, Picked) = if !named.is_empty() {
            (named.into_iter().map(|n| held[n]).collect::<Vec<_>>(), Picked::Words)
        } else {
            // The line's words name none of them: those who touched a member's crate, newest first; else all it has.
            let touched: Vec<&Landed> = suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| members.iter().any(|(red, _)| touches_crate(l, &red.test))).take(RED_NAMED).collect();
            if touched.is_empty() {
                (suspects.iter().rev().filter_map(|c| state.landeds.get(c)).take(RED_NAMED).collect(), Picked::Suspects)
            } else {
                (touched, Picked::Crate)
            }
        };
        let n = members.len();
        let commit = head.as_str().get(..12).unwrap_or_default();
        let first = crypto::sha256_hex(format!("{head}:{line}").as_bytes());
        let what = format!("first reds of {n} tests on {} at {commit}: their jobs' commonest says \"{line}\" ({share} of {n})", self.project.trunk);
        let (text, stem, to) = self.red_said(&first[..12], what, &picked, pick, "", true);
        let ids: Vec<ChangeId> = picked.iter().map(|l| l.change.clone()).collect();
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, to);
        state.named.entry(head.clone()).or_default().extend(ids);
        state.told.insert(key);
        state.told.insert(line.to_owned());
        for (red, _) in members {
            state.done.insert((red.test, red.first_red));
        }
        state.dirty = true;
    }

    /// The line a red tell ends with, its order's name, and whom it is for: the suspects' seats, or the room's one line
    /// for the land's lead when none is known. `first` is the stem's first half; `many` says it or them; `pick` says how
    /// the suspects were chosen.
    pub(super) fn red_said(&self, first: &str, what: String, picked: &[&Landed], pick: Picked, job: &str, many: bool) -> (String, String, Option<Whose>) {
        let (none, unnamed, suspects, alone) = if many {
            ("them", "Its words name none of its suspects; the ones who touched a member's crate are", "Its words name none of their suspects; they are", "for them alone")
        } else {
            ("it", "Its words name none of its suspects; the ones who touched its crate are", "Its words name none of its suspects; they are", "for it alone")
        };
        let mut seats: Vec<String> = picked.iter().map(|l| seat_of(&l.author).to_owned()).filter(|s| !s.is_empty()).collect();
        seats.sort();
        seats.dedup();
        let stem = format!("redline-{first}-{}", &crypto::sha256_hex(seats.join(", ").as_bytes())[..12]);
        let (text, to) = if seats.is_empty() {
            // None of its suspects is known: one line in the room, for the one who leads the land.
            let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
            (format!("{what}. No suspect of {none} is known{job}"), Some(Whose { seat, about: stem.clone() }))
        } else {
            let named = picked.iter().map(|l| l.change.0.as_str()).collect::<Vec<_>>().join(", ");
            let names = match pick {
                Picked::Words => "It names one of".to_owned(),
                Picked::Crate => unnamed.to_owned(),
                Picked::Suspects => suspects.to_owned(),
            };
            (format!("{what}. {names} {named} — not yet known which. Nobody is accused and nothing goes out {alone}{job}"), Some(Whose { seat: seats.join(", "), about: stem.clone() }))
        };
        (text, stem, to)
    }

    /// Who hears of this land where its suspects name nobody: the room's one line is addressed to it.
    pub(super) fn lead(&self) -> Option<String> {
        lead_of(self.home, &self.project.name)
    }

    pub(super) fn enter(&self, asked: Asked, by_itself: bool) -> Result<Said, Fault> {
        let (change, entered) = if by_itself {
            let ends = words::say_replaced(&asked);
            let Some(went) = self.desk.enter_again(self.project, asked, self.parts, &Wall)? else { return Ok(Said { done: false, lines: vec![ends] }) };
            went
        } else {
            self.desk.enter(self.project, asked, self.parts, &Wall)?
        };
        let also = self.desk.batch_reds(&change, &entered);
        let (done, mut lines) = words::say(self.project, &change, &entered, self.desk.took_ms(&change, Wall.now_ms())?, self.words, &also);
        lines.extend(self.guest(&change, &entered)?);
        // The answer stands whatever becomes of the ask.
        lines.extend(self.read_first(&change, &entered).unwrap_or_else(|Fault(why)| Some(format!("no reader was asked: {why}"))));
        lines.extend(self.desk.beside(&change, done)?);
        if let Entered::Landed(l) = &entered {
            lines.extend(self.landed_warnings(&change, l));
            self.landed(&change, &l.place.commit);
            if l.change == change.id && l.undoes.is_none() {
                lines.extend(private_names(self.home, self.store, l, &|| with_facts(self.home, |facts| right::checkout(&self.project.name, facts))));
            }
        }
        Ok(Said { done, lines })
    }

    /// Up to 3 short compiler-warning lines on files this landing touched, from the local warm-room type-check file.
    /// Absent or unreadable files say nothing and never wait.
    pub(super) fn landed_warnings(&self, change: &Change, l: &Landed) -> Vec<String> {
        if l.change != change.id || l.undoes.is_some() || l.touched.paths.is_empty() {
            return Vec::new();
        }
        let fallback = self.store.join(".git/land-rooms");
        let dir = self.rooms.unwrap_or(&fallback);
        let mut out = Vec::new();
        for said in room_types_words(dir, &[&l.place.commit, &change.tip]) {
            touched_warnings(&said, &l.touched.paths, &mut out);
            if out.len() == 3 {
                break;
            }
        }
        out
    }

    /// One area at a time read as a whole, asked of one reader (areas.rs). The log is folded once and then as it grows; the
    /// question that is open is in a file, so a process that starts again asks it no second time.
    pub(super) fn ask_for_readings(&self, every_ms: u64, over: &AtomicBool, pause: &(dyn Fn(Duration) + Sync)) {
        let (mut areas, mut from, file) = (Areas::default(), 0, self.orders.join(AREA_ASK));
        let mut last: Option<Ask> = std::fs::read(&file).ok().and_then(|t| serde_json::from_slice(&t).ok()); // fail-open-allow: none was ever asked, and the room takes a key once
        // A question is owed or not at a landing or a reading, and with time alone once in a while.
        let mut again_ms = 0;
        while !over.load(Ordering::SeqCst) {
            let mut new = false;
            loop {
                let page = match self.log.after(from, 1024) {
                    Ok(page) => page,
                    Err(Fault(why)) => break (self.say)(&why),
                };
                let Some(entry) = page.last() else { break };
                from = entry.seq;
                new |= page.iter().any(|e| matches!(e.event, Event::Landed(_) | Event::Reread { .. } | Event::Read { .. }));
                page.iter().for_each(|e| areas.take(e));
            }
            if new || Wall.now_ms() >= again_ms {
                again_ms = Wall.now_ms() + AREA_LOOK_MS;
                if let Err(Fault(why)) = self.ask_for_one(&areas, &mut last, every_ms, &file) {
                    (self.say)(&format!("no area is asked for: {why}"));
                }
            }
            pause(OUTS);
        }
    }

    pub(super) fn ask_for_one(&self, areas: &Areas, last: &mut Option<Ask>, every_ms: u64, file: &Path) -> Result<(), Fault> {
        let fab = Product::fab(&fabhome::beside(self.home), Some(&self.home.join("_global")), Catalog::shipped_fab());
        // The window and the pairs of the other readings; formerly `land.read.deadline_s`.
        const LAND_READ_DEADLINE_S: u64 = 86_400;
        let deadline_ms = LAND_READ_DEADLINE_S.saturating_mul(1000);
        let pairs = next::words_of(&fab, "land.read.pairs")?;
        let now = Wall.now_ms();
        let family = |seat: &str| with_facts(self.home, |facts| right::family_of(seat, facts));
        let global = self.home.join("_global");
        let ask = areas.due(last.as_ref(), now, every_ms, deadline_ms.min(AREA_ANSWER_MS), &mut |area, passed| {
            let (trait_rows, seat_role) = (role_trait_rows(self.home), |seat: &str| alone::seat_record(&global, seat));
            let pick = Picker::new(self.home, &trait_rows, &seat_role);
            // Only one who can answer now, and may say "read" of an area, is asked for it.
            areas.readers(area, passed, now, deadline_ms, &family, &pairs).into_iter()
                .find(|seat| out_why(&pick, seat, &family(seat).unwrap_or_default()).is_none() && self.may(To::Land, seat).is_ok())
        });
        let Some(ask) = ask else { return Ok(()) };
        let Some(words) = areas.question(&ask) else { return Ok(()) };
        // Written before it is asked: a question lost goes to the next after the deadline, and none is asked twice.
        serde_json::to_vec(&ask).map_err(std::io::Error::other).and_then(|t| shared::publish_state(file, &t)).map_err(io(file))?;
        let stem = format!("area-ask-{}", ask.at_ms);
        let to = Whose { seat: ask.seat.clone(), about: stem.clone() };
        self.answer(&self.orders.join(stem), Said { done: false, lines: vec![words] }, Some(to));
        *last = Some(ask);
        Ok(())
    }

    /// A change is on main: a file the front's land-told pass turns into the close of the room's open [ACT] rows of
    /// its lane. It stays until that pass has it, so a close that fails is tried again.
    pub(super) fn landed(&self, change: &Change, commit: &Oid) {
        if let Err(e) = note_landed(self.orders, &change.id.0, commit.as_str(), &change.author, change.tip.as_str()) {
            (self.say)(&format!("{}: {e}", self.orders.display()));
        }
    }

    /// The family of one who reads after the landing: of a proved seat that may read by its record, else as it was said.
    pub(super) fn reader(&self, by: &str, said: String, proved: bool) -> Result<String, Fault> {
        if !proved {
            return Ok(said);
        }
        self.may(self.reads(), by)?;
        with_facts(self.home, |facts| right::family_of(by, facts)).ok_or_else(|| Fault(format!("no record names the model family of {by}. Next: fleet seat set {by} --family NAME")))
    }

    /// The right to enter, asked of the checkout: the one who names or reads a change need not have it in a folder.
    pub(super) fn reads(&self) -> To {
        To::Read(self.project.readers)
    }

    pub(super) fn may(&self, to: To, seat: &str) -> Result<(), Fault> {
        if rehearsal(self.home, self.project) {
            return Ok(());
        }
        let root = with_facts(self.home, |facts| right::checkout(&self.project.name, facts)).map_err(Fault)?;
        judged(to, self.home, self.project, seat, &root).map(drop)
    }

    /// The engine takes it out; the answer is the row it writes.
    /// The owner's, or an asker's, it is ONLY when the front verified that AND signed the order (`proved`).
    pub(super) fn undo(&self, asked: desk::Undo, proved: bool, read_first: bool) -> Result<Said, Fault> {
        let desk::Undo { name, by, why, owner, asker, .. } = asked;
        let (by, why) = (Named::try_from(by).map_err(Fault)?, why + mark(proved));
        let asker = asker && proved;
        if !(owner && proved) {
            self.may(if asker { To::Asks } else { To::Land }, by.as_str())?;
        }
        let rows = self.log.after(0, usize::MAX)?;
        let name = &desk::full_name(&rows, &name)?;
        match desk::only_through(&rows, name) {
            Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
            Some((by, Some(out))) => return Ok(Said { done: true, lines: vec![words::say_gone(name, &by, &out)] }),
            None => {}
        }
        let Some((at, landed)) = desk::to_undo(&rows, name, Wall.now_ms())? else { return Err(unnamed(name, &self.project.name)) };
        if asker {
            desk::asked_by(&rows, (at, landed), by.as_str(), self.home)?;
        }
        let change = &landed.change;
        if let Some((out_seq, commit, because)) = rows[at..].iter().find_map(|e| if let Event::TakenOut { change: c, commit, because, .. } = &e.event { (c == change).then_some((e.seq, commit, because)) } else { None }) {
            let mut lines = vec![format!("out of main already: {} by {commit}", change.0)];
            // The engine puts such a one back by itself, and reads by this row that a person wants it out.
            let may_return = engine::stood_on(because).is_some() || engine::went_with_its_lane(because).is_some_and(|g| !lane_stayed_out(&rows, out_seq, change, commit, g));
            if may_return {
                let now = Wall.now_ms();
                self.log.append(now, Event::Stays { change: change.clone(), by: by.as_str().to_owned(), since_ms: now, why, read_first })?;
                lines[0] += "; it only stood on one that went out, and is not put back";
                if read_first {
                    let asked = rows.iter().rev().find_map(|e| match &e.event {
                        Event::Asked(c) if c.id == *change => Some((c.tip.clone(), c.author.clone(), c.author_family.clone())),
                        _ => None,
                    });
                    let (tip, author, family) = asked.unwrap_or_else(|| {
                        let fam = self.project.family_of(&landed.author, fleetd_land::readers::UNKNOWN);
                        (landed.place.commit.clone(), landed.author.clone(), fam)
                    });
                    let rf = words::ReadFirstAsked { branch: desk::branch_of(change).to_owned(), tip, author, family, undo: Some(commit.clone()) };
                    self.log.append(now, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_read_first_asked(&rf), ended: None })?;
                    lines.push(words::UNDO_READ_FIRST.into());
                }
            }
            return Ok(Said { done: true, lines });
        }
        let from = rows.last().map_or(0, |e| e.seq);
        self.tell.send(Order::Out { change: change.clone(), by, why, read_first }).map_err(|_| Fault("the engine has ended".into()))?;
        // Asked before, it is on its way.
        let mut bad = fleetd_land::bad::Bad::default();
        bad.read(&rows);
        wait_out(self.log, self.orders, change, from, bad.named().contains_key(change), PATIENCE)
    }

    /// Asks the engine to begin the next full round behind main without waiting out `apart_ms`, and says which head it will begin on.
    pub(super) fn round_now(&self) -> Result<Said, Fault> {
        if self.project.tests_behind == TestsBehind::Own {
            return Err(Fault(format!("{} runs its own tests behind main ({})", self.project.name, behind::OWN)));
        }
        (self.follow)()?;
        let rows = self.log.after(0, usize::MAX)?;
        let mut builds = fleetd_land::joined::Builds::default();
        builds.read(&rows);
        let newest = rows.iter().rev().find_map(|e| match &e.event {
            Event::Landed(l) => Some(l.place.commit.clone()),
            _ => None,
        });
        let last_listed = rows.iter().rev().find_map(|e| match &e.event {
            Event::Listed { place, .. } => Some(place.commit.clone()),
            _ => None,
        });
        self.tell.send(Order::Round).map_err(|_| Fault("the engine has ended".into()))?;
        let line = match newest {
            Some(head) if last_listed.as_ref() == Some(&head) => {
                format!("round asked for {}: main at {head} is already listed; the next head will begin its round without waiting", self.project.name)
            }
            Some(head) if builds.good(&head) => {
                format!("round asked for {}: the round will begin on {head}", self.project.name)
            }
            Some(head) => {
                format!("round asked for {}: the round will begin on {head} once its type check passes", self.project.name)
            }
            None => {
                format!("round asked for {}: nothing has landed on {} yet", self.project.name, self.project.trunk)
            }
        };
        Ok(Said { done: true, lines: vec![line] })
    }
}

/// Where a landing put the name of a project registered here into a file the public copy ships, for its author: the
/// public release may stop on it. The release's own judge says so (scripts/public-release names, as main had it
/// before), on this machine, once the change is in and in the thread of its own order: it holds up this answer and
/// no other landing, and no name is in it.
pub(super) fn private_names(home: &Path, store: &Path, l: &Landed, checkout: &dyn Fn() -> Result<PathBuf, String>) -> Vec<String> {
    let show = |commit: &Oid, path: &str| Some(super::git::run(store, &["show", &format!("{commit}:{path}")], PREVIEW_LOOK, &[])).filter(super::git::Ran::ok).map(|r| r.out);
    let Some(manifest) = show(&l.place.commit, MANIFEST_PATH) else { return Vec::new() }; // no public copy is made of it
    let judged = || -> Result<Vec<String>, String> {
        let manifest = ExportManifest::parse(&manifest).map_err(|_| format!("{MANIFEST_PATH} does not parse"))?;
        let paths: Vec<String> = l.touched.paths.iter().cloned().collect();
        let kept = decide_manifest(&manifest, &paths, &[], &[]).0;
        // A file that another one stands in for does not ship, and that other one does.
        let ships = |p: &String| manifest.replace.iter().find(|r| r.from == *p || r.path == *p).map_or_else(|| kept.get(p).is_some_and(|k| k.0), |r| r.from == *p);
        let shipped = paths.iter().filter(|p| ships(p)).cloned().collect::<Vec<_>>().join("\0");
        if shipped.is_empty() {
            return Ok(Vec::new());
        }
        let judge = show(&l.place.parent, "scripts/public-release").ok_or("main had no scripts/public-release")?;
        let script = home.join(desk::DIR).join("names-judge");
        fleetd_infra::fs::replace_atomic(&script, judge.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        let mut cmd = std::process::Command::new("python3");
        cmd.arg("-I").arg(&script).arg("--repo").arg(checkout()?).arg("--seats").arg(home.join("_global/fleetd-front/seats"));
        cmd.arg("names").arg(store).args([l.place.parent.as_str(), l.place.commit.as_str()]);
        let ran = child::capped_and_ended(&mut cmd, Some(shipped.as_bytes()), NAMES_LOOK, 1 << 20).map_err(|e| e.to_string())?;
        // What it printed of a fault stays here: it could hold a name.
        let ended = ran.code().map_or_else(|| format!("no answer in {} s", NAMES_LOOK.as_secs()), |code| format!("the judge ended {code}"));
        if ran.ok() { Ok(ran.out_text().lines().map(|at| format!("{at}: a private project's name stands here; the public release may stop on it")).collect()) } else { Err(ended) }
    };
    judged().unwrap_or_else(|why| vec![format!("private projects' names not looked at: {why}")])
}

/// Local warm-room type-check outputs for the first matching commit (`<commit>.types.<n>.txt`), newest first.
pub(super) fn room_types_words(dir: &Path, commits: &[&Oid]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() }; // fail-open-allow: missing or unreadable room dir means no warning notice
    let mut found: Vec<(usize, std::time::SystemTime, u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((commit, tail)) = name.strip_suffix(".txt").and_then(|s| s.split_once(".types.")) else { continue };
        let Ok(seq) = tail.parse::<u64>() else { continue };
        let Some(rank) = commits.iter().position(|c| c.as_str() == commit) else { continue };
        let mtime = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH); // fail-open-allow: tie-break only
        found.push((rank, mtime, seq, entry.path()));
    }
    let Some(best_rank) = found.iter().map(|(r, _, _, _)| *r).min() else { return Vec::new() };
    found.retain(|(r, _, _, _)| *r == best_rank);
    found.sort_by_key(|(_, t, s, _)| (std::cmp::Reverse(*t), std::cmp::Reverse(*s)));
    found.into_iter().filter_map(|(_, _, _, p)| std::fs::read_to_string(p).ok()).collect() // fail-open-allow: unreadable room file means no warning notice
}

/// Up to 3 deduplicated `warning: FILE:LINE <words>` lines from `said` whose file matches `touched`.
pub(super) fn touched_warnings(said: &str, touched: &BTreeSet<String>, out: &mut Vec<String>) {
    let touches = |file: &str| touched.iter().any(|p| p.strip_suffix(file).is_some_and(|before| before.is_empty() || before.ends_with('/')));
    let mut pending = None::<&str>;
    for raw in said.lines() {
        let line = raw.trim();
        let prev = pending.take();
        let found = if let Some(msg) = prev.filter(|_| line.starts_with("-->")) {
            line.strip_prefix("-->").and_then(|s| s.split_whitespace().next()).and_then(lints::named_file).map(|(f, n)| (f, n, msg))
        } else if let Some((head, msg)) = line.split_once(": warning:") {
            lints::named_file(head.trim()).map(|(f, n)| (f, n, msg.trim()))
        } else {
            if let Some(msg) = line.strip_prefix("warning:").map(str::trim).filter(|m| !m.is_empty() && !m.starts_with('`')) {
                pending = Some(msg);
            }
            None
        };
        let Some((file, Some(num), msg)) = found else { continue };
        if msg.is_empty() || !touches(file) {
            continue;
        }
        let msg: String = msg.chars().take(160).collect();
        let one = format!("warning: {file}:{num} {msg}");
        if !out.contains(&one) {
            out.push(one);
            if out.len() == 3 {
                break;
            }
        }
    }
}

/// Why a named change can not go out now: the engine's second row of one name ([fleetd_land::engine], `way_out`) carries the
/// reason in place of the words it was named with.
pub(super) fn cannot_go<'a>(rows: &'a [Entry], change: &ChangeId) -> Option<&'a str> {
    let mut named = rows.iter().filter_map(|e| match &e.event {
        Event::Stays { change: c, since_ms, why, .. } if c == change => Some((*since_ms, why.as_str())),
        _ => None,
    });
    let mut first = named.next()?;
    named.find_map(|next| {
        let told = next.0 == first.0 && next.1 != first.1;
        first = next;
        told.then_some(next.1)
    })
}

/// Waits for the row that says an undo came to something: the change is out, or the engine took the name up. Whether `accepted`
/// is that it was before this wait began.
pub(super) fn wait_out(log: &Rows, orders: &Path, change: &ChangeId, from: u64, mut accepted: bool, patience: Duration) -> Result<Said, Fault> {
    let from_then = Instant::now();
    // Bound by the patience alone: an engine that never writes a row for this name would else hold one order worker until the process stops.
    while from_then.elapsed() < patience {
        let new = log.after(from, usize::MAX)?;
        for e in &new {
            match &e.event {
                Event::TakenOut { change: c, commit, .. } if c == change => {
                    let with = desk::went_with(&new, change, commit);
                    let after = log.after(from, usize::MAX)?;
                    let back = words::brought_back(&after, commit);
                    let held_rf = desk::undo_held_read_first(&after, commit).then(|| words::UNDO_READ_FIRST.to_owned());
                    let lane = new.iter().filter(|r| r.seq < e.seq).filter_map(|r| match &r.event {
                        Event::TakenOut { change: l, commit: l_out, because, .. }
                            if engine::went_with_its_lane(because) == Some(&c.0)
                                && lane_stayed_out(&after, r.seq, l, l_out, &c.0)
                                && !out_settled(&after, e.seq, l, l_out) =>
                        {
                            Some(format!("with it went {} by {l_out}, a later landing of its lane; its author is told", l.0))
                        }
                        _ => None,
                    });
                    return Ok(Said {
                        done: true,
                        lines: std::iter::once(format!("out of main: {} by {commit}", c.0))
                            .chain(lane)
                            .chain(back)
                            .chain(held_rf)
                            .chain(words::say_with(&with))
                            .collect(),
                    });
                }
                Event::Stays { change: c, by, why, .. } if c == change && fleetd_land::bad::is_withdrawal(by, why) => {
                    return Ok(Said {
                        done: false,
                        lines: vec![
                            format!("not out: {} stays on main: {why}", change.0),
                            format!("next: nothing waits; to ask it anew: fleet land undo {} {}", change.0, why),
                        ],
                    });
                }
                Event::Stays { change: c, .. } if c == change => accepted = true,
                _ => {}
            }
        }
        if let Some(why) = cannot_go(&new, change) {
            return Ok(Said { done: false, lines: vec![
                format!("not out: {}: {why}", change.0),
                format!("next: it is asked again by itself. If later changes stand on it, undo those first; to leave it on main: fleet land undo --withdraw {}", change.0),
            ] });
        }
        if orders.join(STOP).exists() {
            return Err(Fault(format!("{} is not out yet and this process stops", change.0)));
        }
        std::thread::sleep(LOOK);
    }
    if !accepted {
        return Err(Fault(format!("{} is not out, and the engine has written no row of its undo in {} s. Next: fleet land heads shows whether it goes on; ask again if not", change.0, patience.as_secs())));
    }
    Err(Fault(format!("{} is not out yet; the engine goes on with it", change.0)))
}

pub(super) fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// Formats up to `JOBS_SHOWN` newest answered runs for `test` through `upto`, grouped by verdict (failed before passed)
/// with job and box only — never synthetic comparison commits that exist in nobody's checkout.
pub(super) fn format_jobs(rows: &[Entry], test: &TestId, upto: u64, failed: &str, passed: &str) -> String {
    let mut seen: Vec<(bool, String)> = Vec::new();
    let push = |seen: &mut Vec<(bool, String)>, is_failed: bool, job: &str, runner: &str| {
        let place = match (job.trim(), runner.trim()) {
            ("", "") => return,
            (j, "") => j.to_owned(),
            ("", r) => format!("on {r}"),
            (j, r) => format!("{j} on {r}"),
        };
        let key = (is_failed, place);
        if !seen.contains(&key) {
            seen.push(key);
        }
    };
    for e in rows.iter().rev().filter(|e| e.seq <= upto) {
        match &e.event {
            Event::Answered(p) if p.check == Check::Test(test.clone()) => match p.answer {
                Answer::Failed => push(&mut seen, true, &p.job, &p.runner),
                Answer::Passed => push(&mut seen, false, &p.job, &p.runner),
                Answer::NotAnswered(_) => continue,
            },
            Event::PassedBatch(b) if b.tests.iter().any(|item| item.test == *test) => {
                push(&mut seen, false, &b.job, &b.runner);
            }
            _ => continue,
        }
        if seen.len() == JOBS_SHOWN {
            break;
        }
    }
    let mut reds: Vec<String> = Vec::new();
    let mut greens: Vec<String> = Vec::new();
    for (is_failed, place) in seen.into_iter().rev() {
        if is_failed {
            reds.push(place);
        } else {
            greens.push(place);
        }
    }
    let mut parts = Vec::with_capacity(2);
    if !reds.is_empty() {
        parts.push(format!("{failed} in {}", join_and(&reds)));
    }
    if !greens.is_empty() {
        parts.push(format!("{passed} in {}", join_and(&greens)));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Writes a fake `fab` that answers `job list` with the jobs given.
    fn script(at: &Path, body: &str) {
        std::fs::write(at, body).unwrap();
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A folder for one test: empty when it begins, gone when it ends.
    struct Scratch(PathBuf);
    impl std::ops::Deref for Scratch {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf { &self.0 }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    fn scratch(name: &str) -> Scratch {
        let at = std::env::temp_dir().join(format!("g5-stand-clerk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(&at).unwrap();
        Scratch(at)
    }

    #[test]
    fn tests_on_commit_shows_the_test_not_the_settings_and_finished_wins() {
        let root = scratch("tests-on-commit");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let tip = "0".repeat(39) + "1";
        let fake = root.join("fab");

        // Case 1: a command that begins with export FLEET_...=110 shows the test, not the export.
        let jobs = serde_json::json!({"jobs": [
            {"job_id": "job_export", "tip": tip, "state": "SUCCEEDED",
             "command": ["sh", "-c", "export FLEET_SOURCE_CHECKS_WALL_S=110 FLEET_GO_CHECKS_WALL_S=110\ncargo test -p fleetd-gates --lib"],
             "created_ms": 1},
        ]});
        script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
        let said = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
        assert!(said.contains("cargo test -p fleetd-gates --lib"), "the ask must show the test, not the export: {said}");
        assert!(!said.contains("FLEET_SOURCE_CHECKS_WALL_S"), "the export must not appear: {said}");

        // Case 2: cargo test -p X shows cargo test -p X (the whole command, not truncated).
        let jobs = serde_json::json!({"jobs": [
            {"job_id": "job_cargo", "tip": tip, "state": "SUCCEEDED",
             "command": ["cargo", "test", "-p", "fleetd-gates", "--lib"],
             "created_ms": 2},
        ]});
        script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
        let said = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
        assert!(said.contains("cargo test -p fleetd-gates --lib"), "the ask must show the full command: {said}");

        // Case 3: a finished job outranks a running one on the same commit.
        let jobs = serde_json::json!({"jobs": [
            {"job_id": "job_running", "tip": tip, "state": "RUNNING",
             "command": ["cargo", "test", "-p", "fleetd-gates", "--lib"],
             "created_ms": 10},
            {"job_id": "job_finished", "tip": tip, "state": "SUCCEEDED",
             "command": ["cargo", "test", "-p", "fleetd-land", "--lib"],
             "created_ms": 5},
        ]});
        script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
        let said = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
        assert!(said.contains("job_finished"), "a finished job must outrank a running one: {said}");
        assert!(!said.contains("job_running"), "the running job must not be shown when a finished one exists: {said}");

        // Case 4: a running job that is the only one is still shown.
        let jobs = serde_json::json!({"jobs": [
            {"job_id": "job_only_running", "tip": tip, "state": "RUNNING",
             "command": ["cargo", "test", "-p", "fleetd-gates", "--lib"],
             "created_ms": 10},
        ]});
        script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
        let said = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
        assert!(said.contains("job_only_running"), "a running job that is the only one must be shown: {said}");
    }

    #[test]
    fn tests_on_commit_counts_every_real_job_row() {
        let root = scratch("counts-real");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let tip = "0".repeat(39) + "1";
        let fake = root.join("fab");
        let mut wrong: Vec<String> = Vec::new();

        let mut one = |name: &str, job: serde_json::Value, want: &str, forbid: &str| {
            let jobs = serde_json::json!({"jobs": [job]});
            script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
            let said = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
            if !said.contains(want) {
                wrong.push(format!("{name}: want '{want}' in the line, got '{said}'"));
            }
            if !forbid.is_empty() && said.contains(forbid) {
                wrong.push(format!("{name}: '{forbid}' must not stand in the line, got '{said}'"));
            }
        };
        let base = |id: &str, state: &str| serde_json::json!({
            "job_id": id, "tip": tip, "state": state,
            "command": ["cargo", "test", "-p", "fleetd-gates", "--lib"], "created_ms": 1,
        });

        // The pain case itself: 1 test of 356, fab's own words for it.
        let mut j = base("job_one", "SUCCEEDED");
        j["tests_ran"] = serde_json::json!(1);
        j["test_summary"] = serde_json::json!("1 test");
        one("1 test of 356 (fab words)", j, "job_one (SUCCEEDED, 1 test)", "");

        // A whole run: fab writes the bare count, no ", 0 failed, 0 skipped".
        let mut j = base("job_all", "SUCCEEDED");
        j["tests_ran"] = serde_json::json!(356);
        j["test_summary"] = serde_json::json!("356 tests");
        one("356 tests (fab words)", j, "job_all (SUCCEEDED, 356 tests)", "");

        // A red run: fab's summary carries the failed count.
        let mut j = base("job_red", "FAILED");
        j["tests_ran"] = serde_json::json!(1);
        j["test_summary"] = serde_json::json!("1 test (1 failed)");
        one("FAILED with 1 test (1 failed)", j, "job_red (FAILED, 1 test (1 failed))", "");

        // A run of 0 tests, as fab writes it (log_says.rs:1636 names the crate).
        let mut j = base("job_zero", "SUCCEEDED");
        j["tests_ran"] = serde_json::json!(0);
        j["test_summary"] = serde_json::json!("0 tests in fleetd-planner");
        one("0 tests", j, "job_zero (SUCCEEDED, ran NO test)", "");

        // An ended job fab gave no summary of its own.
        one("ended, no summary", base("job_none", "SUCCEEDED"),
            "job_none (SUCCEEDED, how many tests ran is not known)", "");

        // A cancelled job: ended, and fab kept no summary of its run.
        one("CANCELLED, no summary", base("job_cancel", "CANCELLED"),
            "job_cancel (CANCELLED, how many tests ran is not known)", "");

        // A running job stays as today: no count clause at all.
        let mut j = base("job_run", "RUNNING");
        j["tests_ran"] = serde_json::json!(356);
        j["test_summary"] = serde_json::json!("356 tests");
        one("RUNNING", j, "job_run (RUNNING)", "not known");

        // A job still in fab's queue: fab never writes QUEUED, a waiting job is ACCEPTED (store.rs:79). It has run no
        // test yet, so it stays as today.
        one("ACCEPTED (fab queue), no summary", base("job_q", "ACCEPTED"), "job_q (ACCEPTED)", "not known");

        // A job dispatched to a node, not yet running.
        one("DISPATCHED, no summary", base("job_d", "DISPATCHED"), "job_d (DISPATCHED)", "not known");

        // A summary fab kept but no count beside it.
        let mut j = base("job_sum_only", "SUCCEEDED");
        j["test_summary"] = serde_json::json!("13 of 543 tests, those of what you changed; all: 543");
        one("summary, no tests_ran", j, "job_sum_only (SUCCEEDED, 13 of 543 tests, those of what you changed; all: 543)", "");

        // A null summary (fab erases the key on a retry) beside a count.
        let mut j = base("job_null", "SUCCEEDED");
        j["test_summary"] = serde_json::json!(null);
        j["tests_ran"] = serde_json::json!(7);
        one("null summary, tests_ran 7", j, "job_null (SUCCEEDED, 7 test(s) ran)", "");

        // An empty summary beside a count.
        let mut j = base("job_empty", "SUCCEEDED");
        j["test_summary"] = serde_json::json!("");
        j["tests_ran"] = serde_json::json!(7);
        one("empty summary, tests_ran 7", j, "job_empty (SUCCEEDED, 7 test(s) ran)", "");

        // The command still stands after the count.
        let mut j = base("job_cmd", "SUCCEEDED");
        j["tests_ran"] = serde_json::json!(2);
        j["test_summary"] = serde_json::json!("2 tests");
        one("command still shown", j, "job_cmd (SUCCEEDED, 2 tests), cargo test -p fleetd-gates --lib", "");

        assert!(wrong.is_empty(), "wrong rows:\n{}", wrong.join("\n"));
    }
}
